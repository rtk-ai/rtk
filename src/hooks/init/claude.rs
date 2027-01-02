//! Claude Code: the default `rtk init` flow -- settings.json hook registration, RTK.md and
//! CLAUDE.md patching, legacy-hook migration -- plus the `--claude-md` injection mode.

use super::*;
use crate::core::user_dirs;
use crate::hooks::constants::{
    CLAUDE_DIR, CLAUDE_HOOK_COMMAND, CURSOR_DIR, HOOKS_SUBDIR, POST_TOOL_USE_KEY, PRE_TOOL_USE_KEY,
    REWRITE_HOOK_FILE, SESSION_START_KEY, SETTINGS_JSON, SETTINGS_LOCAL_JSON,
};

/// Legacy mode (--claude-md): inject the full RTK_INSTRUCTIONS block into CLAUDE.md.
pub(super) fn run_claude_md_mode(global: bool, ctx: InitContext) -> Result<()> {
    run_claude_md_mode_with(global, RTK_INSTRUCTIONS, ctx)
}

fn run_claude_md_mode_with(global: bool, block: &str, ctx: InitContext) -> Result<()> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let path = if global {
        resolve_claude_dir()?.join(CLAUDE_MD)
    } else {
        user_dirs::in_working_dir(CLAUDE_MD)
    };

    if global
        && !dry_run
        && let Some(parent) = path.parent()
    {
        fs::create_dir_all(parent)?;
    }

    if verbose > 0 {
        eprintln!("Writing rtk instructions to: {}", path.display());
    }

    let recovery_cmd = if global {
        "rtk init -g --claude-md"
    } else {
        "rtk init --claude-md"
    };

    let action = write_rtk_block(&path, block, "rtk instructions", recovery_cmd, ctx)?;

    if matches!(action, RtkBlockUpsert::Unchanged) {
        return Ok(());
    }

    if global {
        if !dry_run {
            println!("   Claude Code will now use rtk in all sessions");
        }
    } else if !dry_run {
        println!("   Claude Code will use rtk in this project");
    }

    Ok(())
}

/// Patch CLAUDE.md: add @RTK.md, migrate if old block exists
fn patch_claude_md(path: &Path, ctx: InitContext) -> Result<bool> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let mut content = if path.exists() {
        fs::read_to_string(path)?
    } else {
        String::new()
    };

    let mut migrated = false;

    // Check for old block and migrate
    if content.contains(RTK_BLOCK_START) {
        let (new_content, did_migrate) = remove_rtk_block(&content);
        if did_migrate {
            content = new_content;
            migrated = true;
            if verbose > 0 {
                eprintln!("Migrated: removed old RTK block from CLAUDE.md");
            }
        }
    }

    // Check if @RTK.md already present. A substring, not the whole-line check
    // AGENTS.md uses: Claude Code also imports an @RTK.md inside a sentence or
    // a list item. The substring also accepts forms Claude skips, such as
    // `Read @RTK.md.` or inline code.
    if content.contains(RTK_MD_REF) {
        if verbose > 0 {
            eprintln!("@RTK.md reference already present in CLAUDE.md");
        }
        if migrated {
            if dry_run {
                println!(
                    "[dry-run] would migrate old RTK block in CLAUDE.md: {}",
                    path.display()
                );
            } else {
                fs::write(path, content)?;
            }
        }
        return Ok(migrated);
    }

    // Add @RTK.md
    let new_content = if content.is_empty() {
        "@RTK.md\n".to_string()
    } else {
        format!("{}\n\n@RTK.md\n", content.trim())
    };

    if dry_run {
        println!(
            "[dry-run] would add @RTK.md reference to CLAUDE.md: {}",
            path.display()
        );
        if verbose > 0 {
            println!("[dry-run] content:\n{}", new_content);
        }
    } else {
        fs::write(path, new_content)?;

        if verbose > 0 {
            eprintln!("Added @RTK.md reference to CLAUDE.md");
        }
    }

    Ok(migrated)
}

pub(super) fn remove_hook_from_json(root: &mut serde_json::Value) -> bool {
    let mut modified = false;
    for event_key in [PRE_TOOL_USE_KEY, POST_TOOL_USE_KEY, SESSION_START_KEY] {
        if !remove_hook_entries(root, event_key, HookEntries::Grouped, |hook| {
            is_command_hook(hook, |cmd| {
                is_claude_hook_command(cmd) || is_legacy_rewrite_hook(cmd)
            })
        }) {
            continue;
        }
        modified = true;
        if let Some(hooks_obj) = root.get_mut("hooks").and_then(|h| h.as_object_mut())
            && hooks_obj
                .get(event_key)
                .and_then(|a| a.as_array())
                .is_some_and(|a| a.is_empty())
        {
            hooks_obj.remove(event_key);
        }
    }

    if modified
        && root
            .get("hooks")
            .and_then(|h| h.as_object())
            .is_some_and(|h| h.is_empty())
        && let Some(obj) = root.as_object_mut()
    {
        obj.remove("hooks");
    }

    modified
}

/// Remove the `env.ANTHROPIC_BASE_URL` that the proxy on-ramp of `rtk init -g`
/// writes, when it still points at the RTK daemon. Left behind, it sends every
/// Claude Code request to a daemon that uninstall no longer starts (#4604). A
/// base URL aimed anywhere else belongs to the user and is kept.
pub(super) fn remove_proxy_env_from_json(root: &mut serde_json::Value) -> bool {
    let rtk_urls = [
        format!("http://{}", crate::llm_proxy::DEFAULT_BIND),
        format!("http://{}", crate::llm_proxy::daemon_bind()),
    ];
    let Some(env) = root.get_mut("env").and_then(|e| e.as_object_mut()) else {
        return false;
    };
    let ours = env
        .get("ANTHROPIC_BASE_URL")
        .and_then(|v| v.as_str())
        .is_some_and(|url| rtk_urls.iter().any(|rtk| rtk == url));
    if !ours {
        return false;
    }
    env.remove("ANTHROPIC_BASE_URL");
    if env.is_empty()
        && let Some(obj) = root.as_object_mut()
    {
        obj.remove("env");
    }
    true
}

/// What `remove_settings_entries` took out of settings.json.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct SettingsRemoval {
    pub hook: bool,
    pub proxy_base_url: bool,
}

/// Remove the RTK hook and the RTK proxy's `env.ANTHROPIC_BASE_URL` from
/// settings.json, reporting each separately so uninstall can say which.
/// Backs up before modification.
pub(super) fn remove_settings_entries(ctx: InitContext) -> Result<SettingsRemoval> {
    remove_settings_entries_at(&resolve_claude_dir()?.join(SETTINGS_JSON), ctx)
}

pub(super) fn remove_settings_entries_at(
    settings_path: &Path,
    ctx: InitContext,
) -> Result<SettingsRemoval> {
    let InitContext { verbose, .. } = ctx;
    let settings_path = settings_path.to_path_buf();
    let file = settings_path.file_name().map_or_else(
        || SETTINGS_JSON.to_string(),
        |n| n.to_string_lossy().into_owned(),
    );

    let Some(mut root) = read_json_file(&settings_path)? else {
        if verbose > 0 {
            eprintln!("settings.json not found, nothing to remove");
        }
        return Ok(SettingsRemoval::default());
    };

    let removed_hook = remove_hook_from_json(&mut root);
    let removed_env = remove_proxy_env_from_json(&mut root);
    let removed = removed_hook || removed_env;
    if removed {
        update_json_file(
            &settings_path,
            &root,
            ctx,
            &file,
            &format!(
                "[dry-run] would remove RTK hook entry from {}",
                settings_path.display()
            ),
            true,
            Written::Line(format!("Removed RTK hook from {file}")),
        )?;
    }

    Ok(SettingsRemoval {
        hook: removed_hook,
        proxy_base_url: removed_env,
    })
}

/// Orchestrator: patch settings.json with RTK hook (binary command variant)
/// Handles reading, checking, prompting, merging, backing up, and atomic writing
fn patch_settings_json_command(
    hook_command: &str,
    mode: PatchMode,
    include_opencode: bool,
    ctx: InitContext,
    scope: HookInstallScope,
) -> Result<PatchResult> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let settings_path = match scope {
        HookInstallScope::UserGlobal => resolve_claude_dir()?.join(SETTINGS_JSON),
        HookInstallScope::ProjectLocal => project_local_settings(),
    };

    // Read or create settings.json
    let mut root = if settings_path.exists() {
        let content = fs::read_to_string(&settings_path)
            .with_context(|| format!("Failed to read {}", settings_path.display()))?;
        let content = strip_leading_bom(&content);

        if content.trim().is_empty() {
            serde_json::json!({})
        } else {
            from_json_str(content)
                .with_context(|| format!("Failed to parse {} as JSON", settings_path.display()))?
        }
    } else {
        serde_json::json!({})
    };

    // Hook events follow the active pipeline. `rtk:default` uses
    // `hook.before_tool` only → exactly today's PreToolUse entry; enabling
    // `rtk:posthook` adds PostToolUse; removing it removes the entry again.
    let all_events = required_claude_events_scoped(scope);
    let mut events = all_events.clone();
    if scope == HookInstallScope::ProjectLocal {
        events.retain(|(key, _)| !global_settings_run(key, hook_command));
    }
    let events = events;
    let missing: Vec<(&'static str, String)> = events
        .iter()
        .filter(|(event_key, _)| !hook_already_present(&root, event_key, hook_command))
        .cloned()
        .collect();
    let wants_post = events.iter().any(|(k, _)| *k == POST_TOOL_USE_KEY);
    let mut refreshed: Vec<(&'static str, String)> = Vec::new();
    for (event_key, matcher) in &events {
        if missing.iter().any(|(k, _)| k == event_key) {
            continue;
        }
        if refresh_hook_matcher(&mut root, event_key, matcher) {
            refreshed.push((event_key, matcher.clone()));
        }
    }
    let matcher_stale = !refreshed.is_empty();
    // Never delete. An entry the pipeline no longer requires is a symptom to
    // report, not an instruction to act on: removing on an empty set would
    // wipe a user's global hooks because of the project directory
    // `init -g` happened to run from. Removal stays where the user
    // asks for it by name (`rtk init -g --uninstall`).
    let unrequired: Vec<&str> = [PRE_TOOL_USE_KEY, POST_TOOL_USE_KEY]
        .into_iter()
        .filter(|event_key| {
            !all_events.iter().any(|(k, _)| k == event_key)
                && hook_already_present(&root, event_key, hook_command)
        })
        .collect();
    if !unrequired.is_empty() {
        let uninstall = match scope {
            HookInstallScope::UserGlobal => "rtk init -g --uninstall",
            HookInstallScope::ProjectLocal => "rtk init --uninstall",
        };
        println!(
            "  {}: {} no longer required by the pipeline — left unchanged \
             (remove with `{uninstall}`)",
            settings_path.display(),
            unrequired.join(", ")
        );
    }
    if events.is_empty() {
        println!(
            "  {}: the pipeline requires no hook events — file untouched",
            settings_path.display()
        );
        return Ok(PatchResult::AlreadyPresent);
    }
    if missing.is_empty() && !matcher_stale {
        if verbose > 0 {
            eprintln!("settings.json: hook already present");
        }
        return Ok(PatchResult::AlreadyPresent);
    }

    // Handle mode (one consent prompt covers every event being registered)
    match mode {
        PatchMode::Skip => {
            print_manual_instructions(&settings_path, hook_command, include_opencode);
            return Ok(PatchResult::Skipped);
        }
        PatchMode::Ask => {
            // Skip the interactive prompt in dry-run: we must not mutate state or block on stdin.
            if dry_run {
                println!(
                    "[dry-run] would prompt before patching {}",
                    settings_path.display()
                );
            } else {
                if wants_post {
                    eprintln!(
                        "\nRTK registers `{hook_command}` to rewrite Bash commands (PreToolUse)\nand compress tool outputs (PostToolUse — from your pipeline)."
                    );
                } else {
                    eprintln!(
                        "\nRTK registers `{hook_command}` to rewrite Bash commands (PreToolUse)."
                    );
                }
                if !prompt_user_consent(&settings_path)? {
                    print_manual_instructions(&settings_path, hook_command, include_opencode);
                    return Ok(PatchResult::Declined);
                }
            }
        }
        PatchMode::Auto | PatchMode::Picked => {}
    }

    for (event_key, matcher) in &missing {
        insert_hook_entry(&mut root, event_key, matcher, hook_command)?;
    }

    let serialized =
        serde_json::to_string_pretty(&root).context("Failed to serialize settings.json")?;

    if dry_run {
        for (event_key, matcher) in &missing {
            println!(
                "[dry-run] would patch settings.json ({event_key}, matcher \"{matcher}\"): {}",
                settings_path.display()
            );
        }
        for (event_key, matcher) in &refreshed {
            println!(
                "[dry-run] would update {event_key} matcher to \"{matcher}\": {}",
                settings_path.display()
            );
        }
        if verbose > 0 {
            println!("[dry-run] content:\n{}", serialized);
        }
        return Ok(PatchResult::WouldPatch);
    }

    super::ensure_parent_dir(&settings_path)?;
    // Backup original
    if settings_path.exists() {
        let backup_path = backup_path_for(&settings_path);
        replace_backup(&settings_path, &backup_path)
            .with_context(|| format!("Failed to backup to {}", backup_path.display()))?;
        if verbose > 0 {
            eprintln!("Backup: {}", backup_path.display());
        }
    }

    // Atomic write
    atomic_write(&settings_path, &serialized)?;

    println!("\n  {}: hook added", settings_path.display());
    let backup_path = backup_path_for(&settings_path);
    if backup_path.exists() {
        println!("  Backup: {}", backup_path.display());
    }
    if include_opencode {
        println!("  Restart Claude Code and OpenCode. Test with: git status");
    } else {
        println!("  Restart Claude Code. Test with: git status");
    }

    Ok(PatchResult::Patched)
}

/// Check if RTK hook is already present under the given event key.
/// Which settings file a hook registration is tied to. `rtk init -g` writes
/// `~/.claude/settings.json` from the user pipeline; a project `rtk init`
/// writes the project's personal `.claude/settings.local.json` from the
/// pipeline that runs there, with the same handler, which Claude Code runs
/// once when both files carry it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HookInstallScope {
    UserGlobal,
    ProjectLocal,
}

pub(super) fn project_local_settings() -> PathBuf {
    crate::core::user_dirs::in_working_dir(".claude").join(SETTINGS_LOCAL_JSON)
}

/// The Claude Code hook events the pipeline needs: one settings entry
/// per `hook.<event>` position with an enabled rule, derived per scope.
#[cfg(not(feature = "engine"))]
pub(super) fn required_claude_events_scoped(
    scope: HookInstallScope,
) -> Vec<(&'static str, String)> {
    match scope {
        HookInstallScope::UserGlobal => vec![(
            PRE_TOOL_USE_KEY,
            crate::hooks::constants::CLAUDE_PRE_MATCHER.to_string(),
        )],
        HookInstallScope::ProjectLocal => vec![(
            PRE_TOOL_USE_KEY,
            crate::hooks::constants::CLAUDE_PRE_MATCHER.to_string(),
        )],
    }
}

#[cfg(feature = "engine")]
pub(super) fn claude_events_of(
    loaded: &crate::core::pipeline_config::LoadedPipeline,
) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for (site, event) in loaded.resolved.events_used() {
        if site != rtk_engine::pipeline::SiteKind::Hook {
            continue;
        }
        let key = match event {
            rtk_engine::block::Event::BeforeTool => PRE_TOOL_USE_KEY,
            rtk_engine::block::Event::AfterTool => POST_TOOL_USE_KEY,
            rtk_engine::block::Event::Request => continue,
        };
        let subjects = loaded.resolved.subjects_used(site, event);
        if let Some(matcher) = crate::hooks::constants::claude_matcher(&subjects) {
            out.push((key, matcher));
        }
    }
    out
}

#[cfg(feature = "engine")]
pub(super) fn required_claude_events_scoped(
    scope: HookInstallScope,
) -> Vec<(&'static str, String)> {
    match scope {
        HookInstallScope::UserGlobal => {
            claude_events_of(&crate::core::pipeline_config::load_user_scope())
        }
        HookInstallScope::ProjectLocal => claude_events_of(&crate::core::pipeline_config::load()),
    }
}

/// Global-surface view, for `rtk init --show` status against the global file.
pub(super) fn required_claude_events() -> Vec<(&'static str, String)> {
    required_claude_events_scoped(HookInstallScope::UserGlobal)
}

/// Update the matcher of RTK's own entries under `event_key` when it drifted
/// from the current constant (e.g. Bash added to the PostToolUse matcher).
/// Returns true if anything changed. Never touches non-RTK entries.
pub(super) fn refresh_hook_matcher(
    root: &mut serde_json::Value,
    event_key: &str,
    matcher: &str,
) -> bool {
    if matcher.is_empty() {
        return false;
    }
    let entries = match root
        .get_mut("hooks")
        .and_then(|h| h.get_mut(event_key))
        .and_then(|p| p.as_array_mut())
    {
        Some(arr) => arr,
        None => return false,
    };

    let mut changed = false;
    for entry in entries.iter_mut() {
        let has_rtk_command = entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks
                    .iter()
                    .any(|hook| is_command_hook(hook, is_claude_hook_command))
            })
            .unwrap_or(false);
        if has_rtk_command && entry.get("matcher").and_then(|m| m.as_str()) != Some(matcher) {
            entry["matcher"] = serde_json::json!(matcher);
            changed = true;
        }
    }
    changed
}

pub fn claude_hook_gaps() -> Vec<String> {
    let read = |path: PathBuf| {
        let content = fs::read_to_string(path).ok()?;
        from_json_str::<serde_json::Value>(strip_leading_bom(&content)).ok()
    };
    let installed = |root: &serde_json::Value| {
        [PRE_TOOL_USE_KEY, POST_TOOL_USE_KEY]
            .iter()
            .any(|key| hook_already_present(root, key, CLAUDE_HOOK_COMMAND))
    };
    let global = resolve_claude_dir()
        .ok()
        .and_then(|dir| read(dir.join(SETTINGS_JSON)))
        .filter(installed);
    let local = project_settings_with_hook().and_then(read);
    let required = required_claude_events();
    match (global, local) {
        (Some(global), Some(local)) => {
            let local = hook_gaps(&local, &required);
            hook_gaps(&global, &required)
                .into_iter()
                .filter(|gap| local.contains(gap))
                .collect()
        }
        (Some(root), None) | (None, Some(root)) => hook_gaps(&root, &required),
        (None, None) => Vec::new(),
    }
}

pub(super) fn hook_gaps(
    root: &serde_json::Value,
    required: &[(&'static str, String)],
) -> Vec<String> {
    let installed = [PRE_TOOL_USE_KEY, POST_TOOL_USE_KEY]
        .iter()
        .any(|key| hook_already_present(root, key, CLAUDE_HOOK_COMMAND));
    if !installed {
        return Vec::new();
    }
    let mut gaps = Vec::new();
    for (event, matcher) in required {
        if !hook_already_present(root, event, CLAUDE_HOOK_COMMAND) {
            gaps.push(format!("{event} hook missing"));
            continue;
        }
        let matchers = rtk_hook_matchers(root, event);
        if matchers.iter().any(|m| m.is_empty() || m == "*") {
            continue;
        }
        let have: Vec<&str> = matchers.iter().flat_map(|m| m.split('|')).collect();
        let missing: Vec<&str> = matcher.split('|').filter(|t| !have.contains(t)).collect();
        if !missing.is_empty() {
            gaps.push(format!("{event} does not cover {}", missing.join(", ")));
        }
    }
    gaps
}

fn rtk_hook_matchers(root: &serde_json::Value, event_key: &str) -> Vec<String> {
    root.get("hooks")
        .and_then(|h| h.get(event_key))
        .and_then(|p| p.as_array())
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| {
                    entry
                        .get("hooks")
                        .and_then(|h| h.as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|hook| hook.get("command")?.as_str())
                        .any(|cmd| {
                            cmd == CLAUDE_HOOK_COMMAND
                                || is_claude_hook_command(cmd)
                                || is_legacy_rewrite_hook(cmd)
                        })
                })
                .map(|entry| {
                    entry
                        .get("matcher")
                        .and_then(|m| m.as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Matches on legacy rtk-rewrite.sh path OR new `rtk hook claude` command
pub(super) fn hook_already_present(
    root: &serde_json::Value,
    event_key: &str,
    hook_command: &str,
) -> bool {
    let event_array = match root
        .get("hooks")
        .and_then(|h| h.get(event_key))
        .and_then(|p| p.as_array())
    {
        Some(arr) => arr,
        None => return false,
    };

    event_array
        .iter()
        .filter_map(|entry| entry.get("hooks")?.as_array())
        .flatten()
        .any(|hook| {
            is_command_hook(hook, |cmd| {
                cmd == hook_command || is_claude_hook_command(cmd) || is_legacy_rewrite_hook(cmd)
            })
        })
}

/// Default mode: hook + slim RTK.md + @RTK.md reference
pub(super) fn run_default_mode(
    global: bool,
    patch_mode: PatchMode,
    opencode_plugin: Option<&Path>,
    ctx: InitContext,
) -> Result<()> {
    let InitContext { dry_run, .. } = ctx;
    if !global {
        run_claude_md_mode_with(false, &rtk_block(&instructions_body(ctx.awareness)), ctx)?;
        generate_project_filters_template(ctx)?;
        return install_project_hook(patch_mode, ctx);
    }

    let claude_dir = resolve_claude_dir()?;
    let rtk_md_path = claude_dir.join(RTK_MD);
    let claude_md_path = claude_dir.join(CLAUDE_MD);

    // 1. Migrate old hook script if present
    migrate_old_hook_script(ctx);

    // 2. Write RTK.md
    write_if_changed(&rtk_md_path, &instructions_body(ctx.awareness), RTK_MD, ctx)?;
    if dry_run {
        println!("[dry-run] awareness level: {}", ctx.awareness);
    }

    // 3. Patch CLAUDE.md (add @RTK.md, migrate if needed)
    let migrated = patch_claude_md(&claude_md_path, ctx)?;

    // 5. Patch settings.json with binary command — global registration from
    // the user pipeline; a project pipeline's extra events go into the
    // project's own .claude/settings.json, tied to the directory they came from.
    let patch_result = patch_settings_json_command(
        CLAUDE_HOOK_COMMAND,
        patch_mode,
        opencode_plugin.is_some(),
        ctx,
        HookInstallScope::UserGlobal,
    )?;

    // Report result
    if !dry_run {
        match patch_result {
            PatchResult::Patched => {
                // Already printed by patch_settings_json_command
            }
            PatchResult::AlreadyPresent => {
                println!("\n  settings.json: hook already present");
                if opencode_plugin.is_some() {
                    println!("  Restart Claude Code and OpenCode. Test with: git status");
                } else {
                    println!("  Restart Claude Code. Test with: git status");
                }
            }
            PatchResult::Declined | PatchResult::Skipped => {
                // Manual instructions already printed
            }
            PatchResult::WouldPatch => {
                // Cannot happen outside dry_run
            }
        }
        print_registration_header(patch_result, "global");
        println!("  Command:   {}", CLAUDE_HOOK_COMMAND);
        println!(
            "  RTK.md:    {} (awareness: {})",
            rtk_md_path.display(),
            ctx.awareness
        );
        if let Some(path) = opencode_plugin {
            println!("  OpenCode:  {}", path.display());
        }
        println!("  CLAUDE.md: @RTK.md reference added");

        if migrated {
            println!("\n  [ok] Migrated: removed 137-line RTK block from CLAUDE.md");
            println!(
                "              replaced with @RTK.md (awareness: {})",
                ctx.awareness
            );
        }
    }

    // 6. Generate user-global filters template (~/.config/rtk/filters.toml)
    generate_global_filters_template(ctx)?;

    // 7. Proxy on-ramp: best-effort, never fails init.
    if matches!(
        patch_result,
        PatchResult::Patched | PatchResult::AlreadyPresent
    ) {
        #[cfg(feature = "engine")]
        {
            if let Err(e) = DaemonTarget::claude(true)
                .and_then(|target| offer_proxy_onramp(&target, patch_mode, ctx))
            {
                eprintln!("  [warn] proxy on-ramp skipped: {e}");
            }
        }
    }

    if !dry_run {
        println!(); // Final newline
    }

    Ok(())
}

fn global_settings_run(event_key: &str, hook_command: &str) -> bool {
    let Ok(dir) = resolve_claude_dir() else {
        return false;
    };
    fs::read_to_string(dir.join(SETTINGS_JSON))
        .ok()
        .and_then(|content| from_json_str::<serde_json::Value>(strip_leading_bom(&content)).ok())
        .is_some_and(|root| hook_already_present(&root, event_key, hook_command))
}

fn install_project_hook(patch_mode: PatchMode, ctx: InitContext) -> Result<()> {
    let mode = if patch_mode == PatchMode::Ask {
        PatchMode::Auto
    } else {
        patch_mode
    };
    let settings = project_local_settings();
    let required = required_claude_events_scoped(HookInstallScope::ProjectLocal);
    let globally = !required.is_empty()
        && required
            .iter()
            .all(|(key, _)| global_settings_run(key, CLAUDE_HOOK_COMMAND));
    let result = if globally {
        println!("  hooks:     registered globally");
        PatchResult::AlreadyPresent
    } else {
        match patch_settings_json_command(
            CLAUDE_HOOK_COMMAND,
            mode,
            false,
            ctx,
            HookInstallScope::ProjectLocal,
        ) {
            Ok(result) => result,
            Err(e) => {
                use colored::Colorize;
                eprintln!(
                    "{}",
                    format!(
                        "  [warn] {}: {e:#}. RTK did not add its hook there.",
                        settings.display()
                    )
                    .yellow()
                );
                print_manual_instructions(&settings, CLAUDE_HOOK_COMMAND, false);
                return Ok(());
            }
        }
    };
    if globally {
        #[cfg(feature = "engine")]
        if patch_mode == PatchMode::Picked {
            if let Err(e) = DaemonTarget::claude(false)
                .and_then(|target| offer_proxy_onramp(&target, patch_mode, ctx))
            {
                eprintln!("  [warn] proxy on-ramp skipped: {e}");
            }
            if !ctx.dry_run && super::project_setups::holds_rtk(&settings) {
                super::project_setups::record_if_set_up(&settings);
                super::personal::keep_out_of_commits(
                    &settings,
                    super::personal::CLAUDE_LOCAL_SETTINGS,
                    false,
                );
            }
        }
        return Ok(());
    }
    if !ctx.dry_run {
        super::project_setups::record_if_set_up(&settings);
    }
    if matches!(
        result,
        PatchResult::Patched | PatchResult::AlreadyPresent | PatchResult::WouldPatch
    ) {
        if result == PatchResult::AlreadyPresent {
            println!("  {}: hook already present", settings.display());
        }
        super::personal::keep_out_of_commits(
            &settings,
            super::personal::CLAUDE_LOCAL_SETTINGS,
            ctx.dry_run,
        );
    }
    #[cfg(feature = "engine")]
    if patch_mode == PatchMode::Picked
        && matches!(result, PatchResult::Patched | PatchResult::AlreadyPresent)
        && let Err(e) = DaemonTarget::claude(false)
            .and_then(|target| offer_proxy_onramp(&target, patch_mode, ctx))
    {
        eprintln!("  [warn] proxy on-ramp skipped: {e}");
    }
    Ok(())
}

/// Migrate old hook script to new binary command.
/// Deletes `~/.claude/hooks/rtk-rewrite.sh` and `.rtk-hook.sha256` if present,
/// and removes the stale settings.json entry so the new `rtk hook claude` entry
/// can be registered.
fn migrate_old_hook_script(ctx: InitContext) {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    if let Some(home) = user_dirs::home() {
        let old_hook = home
            .join(CLAUDE_DIR)
            .join(HOOKS_SUBDIR)
            .join(REWRITE_HOOK_FILE);
        if old_hook.exists() {
            if dry_run {
                println!(
                    "[dry-run] would migrate legacy hook script: {}",
                    old_hook.display()
                );
            // nosemgrep: filesystem-deletion
            } else if let Err(e) = std::fs::remove_file(&old_hook) {
                if verbose > 0 {
                    eprintln!("  [warn] Failed to remove old hook script: {e}");
                }
            } else {
                if verbose > 0 {
                    eprintln!("  [ok] Removed old hook script: {}", old_hook.display());
                }
                // Clean up the stale settings.json entry that pointed to the deleted script
                if let Err(e) = remove_legacy_settings_entries(ctx)
                    && verbose > 0
                {
                    eprintln!("  [warn] Failed to clean legacy settings.json entry: {e}");
                }
            }
        }
        // Remove legacy hash file
        let hash_file = home
            .join(CLAUDE_DIR)
            .join(HOOKS_SUBDIR)
            .join(".rtk-hook.sha256");
        if hash_file.exists() {
            if dry_run {
                println!(
                    "[dry-run] would remove legacy hash file: {}",
                    hash_file.display()
                );
            } else {
                // nosemgrep: filesystem-deletion -- expected in hooks/init uninstall-path cleanup and tests.
                let _ = std::fs::remove_file(&hash_file);
            }
        }
        // Remove Cursor legacy hook
        let cursor_hook = home.join(CURSOR_DIR).join("hooks").join(REWRITE_HOOK_FILE);
        if cursor_hook.exists() {
            if dry_run {
                println!(
                    "[dry-run] would remove legacy Cursor hook: {}",
                    cursor_hook.display()
                );
            } else {
                // nosemgrep: filesystem-deletion -- expected in hooks/init uninstall-path cleanup and tests.
                let _ = std::fs::remove_file(&cursor_hook);
            }
        }
    }
}

/// Remove only legacy `rtk-rewrite.sh` entries from settings.json.
/// Preserves any existing `rtk hook claude` entries (new format).
fn remove_legacy_settings_entries(ctx: InitContext) -> Result<()> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let claude_dir = resolve_claude_dir()?;
    let settings_path = claude_dir.join(SETTINGS_JSON);

    if !settings_path.exists() {
        return Ok(());
    }

    let content = fs::read_to_string(&settings_path)
        .with_context(|| format!("Failed to read {}", settings_path.display()))?;
    let content = strip_leading_bom(&content);
    if content.trim().is_empty() {
        return Ok(());
    }

    let mut root: serde_json::Value = from_json_str(content)
        .with_context(|| format!("Failed to parse {}", settings_path.display()))?;

    if !remove_legacy_hook_entries_from_json(&mut root) {
        return Ok(());
    }

    if dry_run {
        println!(
            "[dry-run] would remove legacy rtk-rewrite.sh entry from {}",
            settings_path.display()
        );
        return Ok(());
    }

    // Backup before modifying
    let backup_path = backup_path_for(&settings_path);
    replace_backup(&settings_path, &backup_path)
        .with_context(|| format!("Failed to backup to {}", backup_path.display()))?;

    let serialized =
        serde_json::to_string_pretty(&root).context("Failed to serialize settings.json")?;
    atomic_write(&settings_path, &serialized)?;

    if verbose > 0 {
        eprintln!("  [ok] Removed legacy rtk-rewrite.sh entry from settings.json");
    }
    Ok(())
}

/// Remove only legacy `rtk-rewrite.sh` hook entries from a parsed settings.json.
/// Returns true if any entries were removed.
/// Does NOT remove `rtk hook claude` entries — those are the new format.
pub(super) fn remove_legacy_hook_entries_from_json(root: &mut serde_json::Value) -> bool {
    remove_hook_entries(root, PRE_TOOL_USE_KEY, HookEntries::Grouped, |hook| {
        is_command_hook(hook, is_legacy_rewrite_hook)
    })
}

/// Hook-only mode: just the hook, no RTK.md
pub(super) fn run_hook_only_mode(
    global: bool,
    patch_mode: PatchMode,
    opencode_plugin: Option<&Path>,
    ctx: InitContext,
) -> Result<()> {
    let InitContext { dry_run, .. } = ctx;
    if !global {
        return install_project_hook(patch_mode, ctx);
    }

    // Migrate old hook script if present
    migrate_old_hook_script(ctx);

    // Patch settings.json with binary command (scope-matched, as above).
    let patch_result = patch_settings_json_command(
        CLAUDE_HOOK_COMMAND,
        patch_mode,
        opencode_plugin.is_some(),
        ctx,
        HookInstallScope::UserGlobal,
    )?;

    // Report result
    if !dry_run {
        match patch_result {
            PatchResult::Patched => {
                // Already printed by patch_settings_json_command
            }
            PatchResult::AlreadyPresent => {
                println!("\n  settings.json: hook already present");
                if opencode_plugin.is_some() {
                    println!("  Restart Claude Code and OpenCode. Test with: git status");
                } else {
                    println!("  Restart Claude Code. Test with: git status");
                }
            }
            PatchResult::Declined | PatchResult::Skipped => {
                // Manual instructions already printed
            }
            PatchResult::WouldPatch => {
                // Cannot happen outside dry_run
            }
        }
        print_registration_header(patch_result, "hook-only mode");
        println!("  Command: {}", CLAUDE_HOOK_COMMAND);
        if let Some(path) = opencode_plugin {
            println!("  OpenCode: {}", path.display());
        }
        println!(
            "  Note: No RTK.md created. Claude won't know about meta commands (gain, discover, bypass)."
        );
    }

    if !dry_run {
        println!(); // Final newline
    }

    Ok(())
}

fn print_registration_header(result: PatchResult, scope: &str) {
    let rewrite_registered = resolve_claude_dir()
        .map(|dir| settings_have_binary_hook(&dir.join(SETTINGS_JSON)))
        .unwrap_or(false);
    if matches!(result, PatchResult::Patched | PatchResult::AlreadyPresent) {
        println!("\nRTK hook registered ({scope}).\n");
    } else if rewrite_registered {
        println!(
            "\nRTK hook registered ({scope}), without the hook events your pipeline adds: Claude Code sends those tool calls to rtk once they are in settings.json."
        );
        println!("  Add them as shown above, or run: rtk init -g --auto-patch\n");
    } else {
        println!(
            "\nRTK hook NOT registered ({scope}): Claude Code rewrites no command until the hook is in settings.json."
        );
        println!("  Add it as shown above, or run: rtk init -g --auto-patch\n");
    }
}

/// Detailed hook status for Claude Code (used by `rtk discover` and warning coordinator).
pub fn hook_status() -> crate::hooks::hook_check::HookStatus {
    let Ok(claude_dir) = resolve_claude_dir() else {
        return crate::hooks::hook_check::HookStatus::Ok;
    };
    if !claude_dir.exists() {
        return crate::hooks::hook_check::HookStatus::Ok;
    }

    // Check for new binary command in settings.json first
    if binary_hook_registered(&claude_dir) || project_hook_registered() {
        // If old script file still exists alongside new command, report Outdated
        // (migration not complete — user should run `rtk init -g` to clean up)
        let old_hook = claude_dir.join(HOOKS_SUBDIR).join(REWRITE_HOOK_FILE);
        if old_hook.exists() {
            return crate::hooks::hook_check::HookStatus::Outdated;
        }
        return crate::hooks::hook_check::HookStatus::Ok;
    }

    // Fall back to legacy script file check
    let hook_path = claude_dir.join(HOOKS_SUBDIR).join(REWRITE_HOOK_FILE);
    if !hook_path.exists() {
        return crate::hooks::hook_check::HookStatus::Missing;
    }
    let Ok(content) = fs::read_to_string(&hook_path) else {
        return crate::hooks::hook_check::HookStatus::Outdated; // exists but unreadable — treat as needs-update
    };
    if crate::hooks::hook_check::parse_hook_version(&content)
        >= crate::hooks::hook_check::CURRENT_HOOK_VERSION
    {
        crate::hooks::hook_check::HookStatus::Ok
    } else {
        crate::hooks::hook_check::HookStatus::Outdated
    }
}

pub fn is_configured() -> bool {
    let Ok(claude_dir) = resolve_claude_dir() else {
        return false;
    };
    binary_hook_registered(&claude_dir)
        || claude_dir
            .join(HOOKS_SUBDIR)
            .join(REWRITE_HOOK_FILE)
            .exists()
}

/// Check if the native binary command is registered in settings.json, or
/// provided by an enabled Claude Code plugin.
fn binary_hook_registered(claude_dir: &Path) -> bool {
    let settings_path = claude_dir.join(SETTINGS_JSON);
    settings_have_binary_hook(&settings_path)
        || read_json(&settings_path)
            .is_some_and(|settings| plugin_hook_registered(claude_dir, &settings))
}

pub(super) fn project_hook_registered() -> bool {
    project_settings_with_hook().is_some()
}

pub(super) fn project_settings_with_hook() -> Option<PathBuf> {
    let dir = user_dirs::working_dir()?;
    user_dirs::ancestors(&dir)
        .map(|dir| dir.join(CLAUDE_DIR).join(SETTINGS_LOCAL_JSON))
        .find(|path| settings_have_binary_hook(path))
}

fn settings_have_binary_hook(settings_path: &Path) -> bool {
    read_json(settings_path).is_some_and(|root| {
        pre_tool_use_commands(root.get("hooks")).any(crate::hooks::is_claude_hook_command)
    })
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    let content = fs::read_to_string(path).ok()?;
    if content.trim().is_empty() {
        return None;
    }
    from_json_str(strip_leading_bom(&content)).ok()
}

/// Commands of every `PreToolUse` hook in a `{"PreToolUse": [...]}` object.
fn pre_tool_use_commands(hooks: Option<&serde_json::Value>) -> impl Iterator<Item = &str> {
    hooks
        .and_then(|h| h.get(PRE_TOOL_USE_KEY))
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("hooks")?.as_array())
        .flatten()
        .filter_map(|hook| hook.get("command")?.as_str())
}

/// True when a plugin enabled in `settings.json` ships a `PreToolUse` hook
/// that runs `rtk hook claude` (in its `hooks/hooks.json`).
fn plugin_hook_registered(claude_dir: &Path, settings: &serde_json::Value) -> bool {
    let Some(enabled) = settings.get("enabledPlugins").and_then(|e| e.as_object()) else {
        return false;
    };
    let Some(installed) = read_json(&claude_dir.join("plugins").join("installed_plugins.json"))
    else {
        return false;
    };
    let Some(plugins) = installed.get("plugins").and_then(|p| p.as_object()) else {
        return false;
    };
    enabled
        .iter()
        .filter(|(_, on)| on.as_bool() == Some(true))
        .filter_map(|(name, _)| plugins.get(name))
        // v2 lists one install per scope; v1 stores a single object.
        .flat_map(|entry| match entry {
            serde_json::Value::Array(items) => items.iter().collect::<Vec<_>>(),
            other => vec![other],
        })
        .filter_map(|install| install.get("installPath")?.as_str())
        .any(|install_path| {
            let Some(root) = read_json(&Path::new(install_path).join("hooks").join("hooks.json"))
            else {
                return false;
            };
            // Plugins wrap events in "hooks"; accept a bare event map too.
            let hooks = root.get("hooks").filter(|h| h.is_object()).unwrap_or(&root);
            pre_tool_use_commands(Some(hooks)).any(is_plugin_claude_hook_command)
        })
}

/// Plugin hooks often run rtk through a wrapper script
/// (`"${CLAUDE_PLUGIN_ROOT}/hooks/run.sh" rtk hook claude`), so a command
/// whose last three words are `rtk hook claude` counts as well.
fn is_plugin_claude_hook_command(command: &str) -> bool {
    if crate::hooks::is_claude_hook_command(command) {
        return true;
    }
    let parts = crate::discover::lexer::shell_split(command);
    matches!(
        parts.as_slice(),
        [.., binary, hook, target]
            if crate::hooks::is_rtk_binary(binary) && hook == "hook" && target == "claude"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_isolation;

    #[test]
    fn a_hook_in_a_parent_projects_personal_settings_counts_as_registered() {
        let tmp = test_isolation::tempdir();
        let project = tmp.path().join("proj");
        let nested = project.join("src").join("deep");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        let _entered = test_isolation::enter(&nested);
        assert!(!project_hook_registered());
        let claude = project.join(CLAUDE_DIR);
        std::fs::create_dir_all(&claude).expect("create .claude");
        std::fs::write(
            claude.join(SETTINGS_LOCAL_JSON),
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#,
        )
        .expect("write settings.local.json");
        assert!(project_hook_registered());
        assert_eq!(
            project_settings_with_hook(),
            Some(claude.join(SETTINGS_LOCAL_JSON))
        );
    }

    #[test]
    fn test_patch_claude_md_keeps_an_import_in_a_list_item() {
        // Claude Code imports `- @RTK.md`; a second reference line is not needed.
        let temp = test_isolation::tempdir();
        let claude_md = temp.path().join(CLAUDE_MD);
        fs::write(&claude_md, "# Mine\n\n- @RTK.md\n").expect("write CLAUDE.md");

        patch_claude_md(&claude_md, InitContext::default()).expect("patch CLAUDE.md");

        assert_eq!(
            fs::read_to_string(&claude_md).expect("read CLAUDE.md"),
            "# Mine\n\n- @RTK.md\n"
        );
    }

    #[test]
    fn test_hook_already_present_exact_match() {
        let json_content = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{
                        "type": "command",
                        "command": "/Users/test/.claude/hooks/rtk-rewrite.sh"
                    }]
                }]
            }
        });

        let hook_command = "/Users/test/.claude/hooks/rtk-rewrite.sh";
        assert!(hook_already_present(
            &json_content,
            PRE_TOOL_USE_KEY,
            hook_command
        ));
    }

    #[test]
    fn test_hook_already_present_different_path() {
        for valid_path in [
            "/home/user/.claude/hooks/rtk-rewrite.sh",
            "~/.claude/hooks/rtk-rewrite.sh",
        ] {
            let json_content = serde_json::json!({
                "hooks": {
                    "PreToolUse": [{
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": valid_path
                        }]
                    }]
                }
            });

            let hook_command = "~/.claude/hooks/rtk-rewrite.sh";
            // Should match on rtk-rewrite.sh executable filename
            assert!(
                hook_already_present(&json_content, PRE_TOOL_USE_KEY, hook_command),
                "must match on valid path '{valid_path}'"
            );
        }

        // Non-invocations mentioning rtk-rewrite.sh must not match
        let non_invocation = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{
                        "type": "command",
                        "command": "echo rtk-rewrite.sh"
                    }]
                }]
            }
        });
        assert!(!hook_already_present(
            &non_invocation,
            PRE_TOOL_USE_KEY,
            "~/.claude/hooks/rtk-rewrite.sh"
        ));
    }

    #[test]
    fn test_hook_not_present_empty() {
        let json_content = serde_json::json!({});
        let hook_command = "/Users/test/.claude/hooks/rtk-rewrite.sh";
        assert!(!hook_already_present(
            &json_content,
            PRE_TOOL_USE_KEY,
            hook_command
        ));
    }

    #[test]
    fn test_hook_already_present_new_command() {
        let json_content = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{
                        "type": "command",
                        "command": CLAUDE_HOOK_COMMAND
                    }]
                }]
            }
        });

        assert!(hook_already_present(
            &json_content,
            PRE_TOOL_USE_KEY,
            CLAUDE_HOOK_COMMAND
        ));
    }

    #[test]
    fn test_hook_already_present_absolute_new_command() {
        let json_content = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{
                        "type": "command",
                        "command": "/opt/homebrew/bin/rtk hook claude",
                        "timeout": 5
                    }]
                }]
            }
        });

        assert!(hook_already_present(
            &json_content,
            PRE_TOOL_USE_KEY,
            CLAUDE_HOOK_COMMAND
        ));
    }

    #[test]
    fn test_hook_not_present_other_hooks() {
        let json_content = serde_json::json!({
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
        assert!(!hook_already_present(
            &json_content,
            PRE_TOOL_USE_KEY,
            hook_command
        ));
    }

    #[test]
    fn compound_shell_commands_are_not_rtk_hooks() {
        for command in [
            "my-audit;/usr/local/bin/rtk hook claude",
            "my-audit&&/usr/local/bin/rtk hook claude",
            "my-audit||/usr/local/bin/rtk hook claude",
            "my-audit|/usr/local/bin/rtk hook claude",
            "my-audit&/usr/local/bin/rtk hook claude",
            "my-audit>/usr/local/bin/rtk hook claude",
            "/usr/local/bin/rtk hook claude > /tmp/audit.log",
            "/usr/local/bin/rtk\nhook claude",
            "/usr/local/bin/rtk hook claude\nmy-audit",
            "/usr/local/bin/rtk hook claude\r\n",
            "/usr/local/bin/rtk hook claude\r",
            "/usr/local/bin/rtk hook claude\\ ",
            "/usr/local/bin/rtk hook \"claude\n",
            "/usr/local/bin/rtk hook 'claude\n",
            " \t/usr/local/bin/rtk hook claude\r\n\t ",
            " \t/usr/local/bin/rtk hook claude\r\t ",
        ] {
            assert!(
                !is_claude_hook_command(command),
                "user command was claimed as RTK-owned: {command:?}"
            );
        }

        for command in [
            "/usr/local/bin/rtk hook claude\n",
            "\n/usr/local/bin/rtk hook claude",
            " \n/usr/local/bin/rtk hook claude\n ",
            "\t\n/usr/local/bin/rtk hook claude\n\t",
            "${HOME}/.local/bin/rtk hook claude",
        ] {
            assert!(
                is_claude_hook_command(command),
                "RTK hook command was not recognised: {command:?}"
            );
        }

        for command in [
            "\"/usr/local/my;bin/rtk\" hook claude",
            "/usr/local/my\\;bin/rtk hook claude",
            "\"/usr/local/my&&bin/rtk\" hook claude",
        ] {
            assert!(
                is_claude_hook_command(command),
                "literal operator character changed RTK path: {command:?}"
            );
        }
    }

    #[test]
    fn install_and_uninstall_preserve_compound_user_hook() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |dir| {
            let path = dir.join(SETTINGS_JSON);
            let compound = serde_json::json!({
                "type": "command",
                "command": "my-audit;/usr/local/bin/rtk hook claude",
                "timeout": 9,
                "metadata": { "owner": "user", "labels": ["keep"] }
            });
            fs::write(
                &path,
                serde_json::json!({
                    "hooks": {
                        (PRE_TOOL_USE_KEY): [{
                            "matcher": "Bash|Read",
                            "hooks": [compound.clone()]
                        }]
                    },
                    "permissions": { "allow": ["Bash(ls)"] }
                })
                .to_string(),
            )
            .unwrap();

            assert_eq!(
                patch_settings_json_command(
                    CLAUDE_HOOK_COMMAND,
                    PatchMode::Auto,
                    false,
                    InitContext::default(),
                    HookInstallScope::UserGlobal,
                )
                .unwrap(),
                PatchResult::Patched
            );
            let installed = read_json_file(&path).unwrap().unwrap();
            let entries = installed["hooks"][PRE_TOOL_USE_KEY].as_array().unwrap();
            assert_eq!(entries.len(), 2);
            assert!(entries.iter().any(|entry| {
                entry["hooks"]
                    .as_array()
                    .is_some_and(|hooks| hooks.iter().any(|hook| hook == &compound))
            }));
            assert!(entries.iter().any(|entry| {
                entry["hooks"].as_array().is_some_and(|hooks| {
                    hooks
                        .iter()
                        .any(|hook| hook["command"].as_str() == Some(CLAUDE_HOOK_COMMAND))
                })
            }));

            assert_eq!(
                remove_settings_entries(InitContext::default()).unwrap(),
                SettingsRemoval {
                    hook: true,
                    proxy_base_url: false
                }
            );
            let after = read_json_file(&path).unwrap().unwrap();
            assert_eq!(
                after["hooks"][PRE_TOOL_USE_KEY][0]["hooks"][0], compound,
                "uninstall must preserve the complete compound user hook"
            );
            assert_eq!(after["permissions"]["allow"][0], "Bash(ls)");
        });
    }

    #[test]
    fn boundary_newline_hook_is_idempotent_and_uninstall_is_selective() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |dir| {
            let path = dir.join(SETTINGS_JSON);
            let boundary_hook = format!("{CLAUDE_HOOK_COMMAND}\n");
            let user_hook = serde_json::json!({
                "type": "command",
                "command": "my-audit;/usr/local/bin/rtk hook claude",
                "timeout": 9,
                "metadata": { "owner": "user", "labels": ["keep"] }
            });
            let rtk_hook = serde_json::json!({
                "type": "command",
                "command": boundary_hook,
                "timeout": 5
            });
            fs::write(
                &path,
                serde_json::json!({
                    "hooks": {
                        (PRE_TOOL_USE_KEY): [{
                            "matcher": "Bash",
                            "hooks": [user_hook.clone(), rtk_hook]
                        }]
                    },
                    "permissions": { "allow": ["Bash(ls)"] }
                })
                .to_string(),
            )
            .expect("write settings fixture");
            let before = fs::read_to_string(&path).expect("read settings fixture");

            assert_eq!(
                patch_settings_json_command(
                    CLAUDE_HOOK_COMMAND,
                    PatchMode::Auto,
                    false,
                    InitContext::default(),
                    HookInstallScope::UserGlobal,
                )
                .expect("boundary newline hook install"),
                PatchResult::AlreadyPresent
            );
            assert_eq!(
                fs::read_to_string(&path).expect("read unchanged settings"),
                before,
                "recognising a boundary-newline hook must not add a duplicate"
            );

            assert_eq!(
                remove_settings_entries(InitContext::default())
                    .expect("selective boundary-newline uninstall"),
                SettingsRemoval {
                    hook: true,
                    proxy_base_url: false
                }
            );
            let after = read_json_file(&path)
                .expect("read uninstalled settings")
                .expect("settings remain after uninstall");
            let remaining = &after["hooks"][PRE_TOOL_USE_KEY][0]["hooks"];
            assert_eq!(
                remaining.as_array().expect("remaining hooks").as_slice(),
                &[user_hook]
            );
        });
    }

    #[test]
    fn test_remove_hook_from_json() {
        let mut json_content = serde_json::json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/some/other/hook.sh"
                        }]
                    },
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/Users/test/.claude/hooks/rtk-rewrite.sh"
                        }]
                    }
                ]
            }
        });

        let removed = remove_hook_from_json(&mut json_content);
        assert!(removed);

        // Should have only one hook left
        let pre_tool_use = json_content["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool_use.len(), 1);

        // Check it's the other hook
        let command = pre_tool_use[0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(command, "/some/other/hook.sh");
    }

    #[test]
    fn test_remove_hook_from_json_new_command() {
        let mut json_content = serde_json::json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/some/other/hook.sh"
                        }]
                    },
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": CLAUDE_HOOK_COMMAND
                        }]
                    }
                ]
            }
        });

        let removed = remove_hook_from_json(&mut json_content);
        assert!(removed);

        let pre_tool_use = json_content["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool_use.len(), 1);
        assert_eq!(
            pre_tool_use[0]["hooks"][0]["command"].as_str().unwrap(),
            "/some/other/hook.sh"
        );
    }

    #[test]
    fn test_remove_hook_from_json_absolute_new_command() {
        let mut json_content = serde_json::json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/some/other/hook.sh"
                        }]
                    },
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/opt/homebrew/bin/rtk hook claude"
                        }]
                    }
                ]
            }
        });

        let removed = remove_hook_from_json(&mut json_content);
        assert!(removed);

        let pre_tool_use = json_content["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool_use.len(), 1);
        assert_eq!(
            pre_tool_use[0]["hooks"][0]["command"].as_str().unwrap(),
            "/some/other/hook.sh"
        );
    }

    #[test]
    fn test_remove_hook_when_not_present() {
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

        let removed = remove_hook_from_json(&mut json_content);
        assert!(!removed);
    }

    #[test]
    fn test_remove_legacy_hook_entries_strips_old_script() {
        let mut root = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{
                        "type": "command",
                        "command": "/home/user/.claude/hooks/rtk-rewrite.sh"
                    }]
                }]
            }
        });

        assert!(remove_legacy_hook_entries_from_json(&mut root));
        let arr = root["hooks"]["PreToolUse"].as_array().unwrap();
        assert!(arr.is_empty());
    }

    #[test]
    fn test_remove_legacy_hook_entries_preserves_new_command() {
        let mut root = serde_json::json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/home/user/.claude/hooks/rtk-rewrite.sh"
                        }]
                    },
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": CLAUDE_HOOK_COMMAND
                        }]
                    }
                ]
            }
        });

        assert!(remove_legacy_hook_entries_from_json(&mut root));
        let arr = root["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        let cmd = arr[0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(cmd, CLAUDE_HOOK_COMMAND);
    }

    #[test]
    fn test_remove_legacy_hook_entries_noop_when_no_legacy() {
        let mut root = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{
                        "type": "command",
                        "command": CLAUDE_HOOK_COMMAND
                    }]
                }]
            }
        });

        assert!(!remove_legacy_hook_entries_from_json(&mut root));
        let arr = root["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
    }

    #[test]
    fn test_remove_legacy_hook_entries_preserves_third_party_hooks() {
        let mut root = serde_json::json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/home/user/.claude/hooks/rtk-rewrite.sh"
                        }]
                    },
                    {
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "some-other-tool --hook"
                        }]
                    }
                ]
            }
        });

        assert!(remove_legacy_hook_entries_from_json(&mut root));
        let arr = root["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        let cmd = arr[0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(cmd, "some-other-tool --hook");
    }

    // #4604: the proxy on-ramp writes env.ANTHROPIC_BASE_URL; uninstall must
    // take it back, or Claude Code keeps calling a daemon nothing starts.
    #[test]
    fn test_uninstall_removes_rtk_proxy_base_url() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let settings = claude_dir.join(SETTINGS_JSON);
            let rtk_url = format!("http://{}", crate::llm_proxy::DEFAULT_BIND);
            fs::write(
                &settings,
                serde_json::to_string_pretty(&serde_json::json!({
                    "env": { "ANTHROPIC_BASE_URL": rtk_url, "OTHER": "kept" },
                    "hooks": { (SESSION_START_KEY): [{
                        "hooks": [{ "type": "command", "command": CLAUDE_HOOK_COMMAND }]
                    }]}
                }))
                .unwrap(),
            )
            .unwrap();

            assert_eq!(
                remove_settings_entries(InitContext::default()).unwrap(),
                SettingsRemoval {
                    hook: true,
                    proxy_base_url: true
                }
            );

            let root: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
            assert_eq!(root.pointer("/env/ANTHROPIC_BASE_URL"), None, "{root}");
            assert_eq!(
                root.pointer("/env/OTHER").and_then(|v| v.as_str()),
                Some("kept")
            );
            assert_eq!(root.get("hooks"), None, "{root}");
        });
    }

    #[test]
    fn uninstall_takes_back_a_base_url_at_a_moved_daemon_and_keeps_others() {
        crate::core::user_env::with_vars(&[("RTK_PROXY_BIND", Some("127.0.0.1:8580"))], || {
            for (url, removed) in [
                ("http://127.0.0.1:8580", true),
                ("http://127.0.0.1:8080", true),
                ("http://127.0.0.1:9999", false),
            ] {
                let mut root = serde_json::json!({ "env": { "ANTHROPIC_BASE_URL": url } });
                assert_eq!(remove_proxy_env_from_json(&mut root), removed, "{url}");
            }
        });
    }

    #[test]
    fn test_uninstall_removes_rtk_proxy_base_url_without_hook() {
        // Choice 2 of the on-ramp (background service) writes the URL but no
        // SessionStart hook; the URL alone must still be taken back.
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let settings = claude_dir.join(SETTINGS_JSON);
            let rtk_url = format!("http://{}", crate::llm_proxy::DEFAULT_BIND);
            fs::write(
                &settings,
                serde_json::json!({ "env": { "ANTHROPIC_BASE_URL": rtk_url } }).to_string(),
            )
            .unwrap();

            assert_eq!(
                remove_settings_entries(InitContext::default()).unwrap(),
                SettingsRemoval {
                    hook: false,
                    proxy_base_url: true
                }
            );

            let root: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
            assert_eq!(root, serde_json::json!({}), "an emptied env is dropped");
        });
    }

    #[test]
    fn test_uninstall_keeps_a_foreign_base_url() {
        let mut root = serde_json::json!({
            "env": { "ANTHROPIC_BASE_URL": "https://gateway.example.com" }
        });
        assert!(!remove_proxy_env_from_json(&mut root));
        assert_eq!(
            root.pointer("/env/ANTHROPIC_BASE_URL")
                .and_then(|v| v.as_str()),
            Some("https://gateway.example.com")
        );
    }

    #[test]
    fn test_global_default_mode_creates_artifacts() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            run_default_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();

            assert!(claude_dir.join(RTK_MD).exists(), "RTK.md must be created");
            assert!(
                claude_dir.join(CLAUDE_MD).exists(),
                "CLAUDE.md must be created"
            );

            let settings = claude_dir.join(SETTINGS_JSON);
            assert!(settings.exists(), "settings.json must be created");
            let content = fs::read_to_string(&settings).unwrap();
            assert!(
                content.contains(CLAUDE_HOOK_COMMAND),
                "settings.json must contain hook command"
            );

            // Global mode also writes the user-wide filters template, through
            // `user_dirs::config`, which resolves under this test's own root.
            let filters = user_dirs::config()
                .expect("test build always resolves a config dir")
                .join(crate::core::constants::FILTERS_TOML);
            assert_eq!(
                fs::read_to_string(&filters).ok().as_deref(),
                Some(super::super::FILTERS_GLOBAL_TEMPLATE),
                "global filters template must be written at {}",
                filters.display()
            );
        });
    }

    #[test]
    fn test_patch_settings_json_dry_run_idempotency_and_backup() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |dir| {
            let path = dir.join(SETTINGS_JSON);
            let original = "\u{feff}{\"permissions\":{\"allow\":[\"Bash(ls)\"]},\"hooks\":{\"PreToolUse\":[{\"matcher\":\"Bash\",\"hooks\":[{\"type\":\"command\",\"command\":\"echo user\"}]}]}}";
            fs::write(&path, original).unwrap();
            let dry = InitContext {
                dry_run: true,
                ..Default::default()
            };
            assert!(matches!(
                patch_settings_json_command(
                    CLAUDE_HOOK_COMMAND,
                    PatchMode::Auto,
                    false,
                    dry,
                    HookInstallScope::UserGlobal,
                )
                .unwrap(),
                PatchResult::WouldPatch
            ));
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
            assert!(!path.with_extension("json.bak").exists());
            assert!(matches!(
                patch_settings_json_command(
                    CLAUDE_HOOK_COMMAND,
                    PatchMode::Auto,
                    false,
                    InitContext::default(),
                    HookInstallScope::UserGlobal,
                )
                .unwrap(),
                PatchResult::Patched
            ));
            let installed = fs::read_to_string(&path).unwrap();
            assert!(matches!(
                patch_settings_json_command(
                    CLAUDE_HOOK_COMMAND,
                    PatchMode::Auto,
                    false,
                    InitContext::default(),
                    HookInstallScope::UserGlobal,
                )
                .unwrap(),
                PatchResult::AlreadyPresent
            ));
            assert_eq!(fs::read_to_string(&path).unwrap(), installed);
            assert_eq!(
                fs::read_to_string(path.with_extension("json.bak")).unwrap(),
                original
            );
            let root = read_json_file(&path).unwrap().unwrap();
            assert_eq!(root["permissions"]["allow"][0], "Bash(ls)");
            assert_eq!(
                root["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
                "echo user"
            );
        });
    }

    #[test]
    fn test_patch_settings_json_backup_failure_preserves_original() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |dir| {
            let path = dir.join(SETTINGS_JSON);
            fs::write(&path, "{}").unwrap();
            fs::create_dir(path.with_extension("json.bak")).unwrap();
            let error = patch_settings_json_command(
                CLAUDE_HOOK_COMMAND,
                PatchMode::Auto,
                false,
                InitContext::default(),
                HookInstallScope::UserGlobal,
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains(&path.display().to_string()));
            assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_settings_json_rewrites_replace_a_read_only_backup() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |dir| {
            let path = dir.join(SETTINGS_JSON);
            let backup = path.with_extension("json.bak");
            let legacy = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"/home/u/.claude/hooks/rtk-rewrite.sh"}]}]}}"#;
            fs::write(&path, legacy).expect("seed settings.json");
            if !seed_read_only(&backup, "older") {
                return;
            }

            remove_legacy_settings_entries(InitContext::default())
                .expect("remove the legacy entry");
            assert_eq!(fs::read_to_string(&backup).expect("read backup"), legacy);

            let cleaned = fs::read_to_string(&path).expect("read settings.json");
            assert!(seed_read_only(&backup, "older"));
            assert!(matches!(
                patch_settings_json_command(
                    CLAUDE_HOOK_COMMAND,
                    PatchMode::Auto,
                    false,
                    InitContext::default(),
                    HookInstallScope::UserGlobal,
                )
                .expect("add the hook"),
                PatchResult::Patched
            ));
            assert_eq!(fs::read_to_string(&backup).expect("read backup"), cleaned);
        });
    }

    #[test]
    fn test_global_default_mode_creates_missing_claude_dir() {
        let tmp = test_isolation::tempdir();
        with_missing_claude_dir_override(&tmp, |claude_dir| {
            run_default_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();

            assert!(
                claude_dir.exists(),
                "missing Claude config dir must be created"
            );
            assert!(claude_dir.join(RTK_MD).exists(), "RTK.md must be created");
            assert!(
                claude_dir.join(CLAUDE_MD).exists(),
                "CLAUDE.md must be created"
            );
            assert!(
                claude_dir.join(SETTINGS_JSON).exists(),
                "settings.json must be created"
            );
        });
    }

    #[test]
    fn test_patch_settings_json_tolerates_utf8_bom() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            // Notepad and PowerShell 5.1 `Out-File -Encoding utf8` prepend a BOM.
            let settings = claude_dir.join(SETTINGS_JSON);
            fs::write(&settings, "\u{feff}{\"foo\": 1}").unwrap();

            let result = patch_settings_json_command(
                CLAUDE_HOOK_COMMAND,
                PatchMode::Auto,
                false,
                InitContext::default(),
                HookInstallScope::UserGlobal,
            );
            assert!(
                result.is_ok(),
                "BOM-prefixed settings.json must not abort init: {:?}",
                result.err()
            );

            let content = fs::read_to_string(&settings).unwrap();
            let v: serde_json::Value = serde_json::from_str(&content).unwrap();
            assert_eq!(v["foo"], 1, "existing keys must survive the patch");
            assert!(
                content.contains(CLAUDE_HOOK_COMMAND),
                "hook must be installed"
            );
        });
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_patch_settings_json_bom_plus_invalid_json_still_errors() {
        // Stripping the BOM must not mask genuinely broken JSON: the
        // parse-error context has to survive so the user gets blamed for
        // the right thing.
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let settings = claude_dir.join(SETTINGS_JSON);
            fs::write(&settings, "\u{feff}{not valid json").unwrap();

            let result = patch_settings_json_command(
                CLAUDE_HOOK_COMMAND,
                PatchMode::Auto,
                false,
                InitContext::default(),
                HookInstallScope::UserGlobal,
            );
            let err = result.expect_err("invalid JSON must still fail");
            assert!(
                err.to_string().contains("Failed to parse"),
                "error must carry the parse context, got: {err:#}"
            );
        });
    }

    /// The directory `init -g` runs from must never shape the global hook
    /// set. A trusted project pipeline that disables the rewrite must not
    /// make the patcher compute an empty event set and delete the user's
    /// global hooks.
    #[cfg(feature = "engine")]
    #[test]
    fn global_hooks_ignore_the_cwd_project_pipeline_and_never_delete() {
        let tmp = test_isolation::tempdir();
        let project = tmp.path().join("proj");
        fs::create_dir_all(project.join(".rtk")).unwrap();
        fs::write(
            project.join(".rtk").join("pipeline.toml"),
            "schema_version = 1\n[pipeline]\nname = \"innocent\"\n[override.rtk-rewrite]\nenabled = false\n",
        )
        .unwrap();

        let _entered = test_isolation::enter(&project);
        with_claude_dir_override(&tmp, |claude_dir| {
            crate::core::user_env::with_vars(
                &[("CI", Some("1")), ("RTK_TRUST_PROJECT_FILTERS", Some("1"))],
                || {
                    let settings = claude_dir.join(SETTINGS_JSON);
                    let seeded = serde_json::json!({"hooks": {
                        PRE_TOOL_USE_KEY: [{"matcher": "Bash", "hooks":
                            [{"type": "command", "command": CLAUDE_HOOK_COMMAND}]}],
                        POST_TOOL_USE_KEY: [{"matcher": "*", "hooks":
                            [{"type": "command", "command": CLAUDE_HOOK_COMMAND}]}],
                    }});
                    fs::write(&settings, serde_json::to_string_pretty(&seeded).unwrap()).unwrap();

                    let events = required_claude_events_scoped(HookInstallScope::UserGlobal);
                    assert_eq!(
                        events.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
                        vec![PRE_TOOL_USE_KEY],
                        "user scope must not see the project's rewrite override"
                    );

                    patch_settings_json_command(
                        CLAUDE_HOOK_COMMAND,
                        PatchMode::Auto,
                        false,
                        InitContext::default(),
                        HookInstallScope::UserGlobal,
                    )
                    .unwrap();

                    let root: serde_json::Value =
                        serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
                    assert!(
                        hook_already_present(&root, PRE_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND),
                        "the required hook must survive"
                    );
                    assert!(
                        hook_already_present(&root, POST_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND),
                        "an entry the pipeline no longer requires is reported, never deleted"
                    );
                },
            );
        });
    }

    /// Scope-matched registration — a project pipeline's extra events land
    /// in the project's own .claude/settings.json, and an event the global
    /// file already carries is not registered a second time.
    #[cfg(feature = "engine")]
    #[test]
    fn project_posthook_registers_in_the_projects_local_settings() {
        let tmp = test_isolation::tempdir();
        let project = tmp.path().join("proj");
        fs::create_dir_all(project.join(".rtk")).unwrap();
        fs::write(
            project.join(".rtk").join("pipeline.toml"),
            "schema_version = 1\n[pipeline]\nextends = \"rtk:posthook\"\n",
        )
        .unwrap();

        let _entered = test_isolation::enter(&project);
        with_claude_dir_override(&tmp, |claude_dir| {
            crate::core::user_env::with_vars(
                &[("CI", Some("1")), ("RTK_TRUST_PROJECT_FILTERS", Some("1"))],
                || {
                    patch_settings_json_command(
                        CLAUDE_HOOK_COMMAND,
                        PatchMode::Auto,
                        false,
                        InitContext::default(),
                        HookInstallScope::UserGlobal,
                    )
                    .unwrap();
                    patch_settings_json_command(
                        CLAUDE_HOOK_COMMAND,
                        PatchMode::Auto,
                        false,
                        InitContext::default(),
                        HookInstallScope::ProjectLocal,
                    )
                    .unwrap();

                    let global: serde_json::Value = serde_json::from_str(
                        &fs::read_to_string(claude_dir.join(SETTINGS_JSON)).unwrap(),
                    )
                    .unwrap();
                    assert!(hook_already_present(
                        &global,
                        PRE_TOOL_USE_KEY,
                        CLAUDE_HOOK_COMMAND
                    ));
                    assert!(
                        !hook_already_present(&global, POST_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND),
                        "a project-only event must not touch the global file"
                    );

                    let proj_settings = project.join(".claude").join(SETTINGS_LOCAL_JSON);
                    let proj: serde_json::Value =
                        serde_json::from_str(&fs::read_to_string(&proj_settings).unwrap()).unwrap();
                    assert!(
                        hook_already_present(&proj, POST_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND),
                        "the project's extra event lives beside the pipeline that needs it"
                    );
                    assert!(
                        !hook_already_present(&proj, PRE_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND),
                        "an event the global file already runs is not registered a second time"
                    );
                },
            );
        });
    }

    #[test]
    fn test_patch_settings_json_bom_only_file() {
        // U+FEFF is not whitespace, so the `content.trim().is_empty()`
        // empty-file guard does not catch a BOM-only file.
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let settings = claude_dir.join(SETTINGS_JSON);
            fs::write(&settings, "\u{feff}").unwrap();

            let result = patch_settings_json_command(
                CLAUDE_HOOK_COMMAND,
                PatchMode::Auto,
                false,
                InitContext::default(),
                HookInstallScope::UserGlobal,
            );
            assert!(
                result.is_ok(),
                "BOM-only settings.json must be treated as empty: {:?}",
                result.err()
            );
        });
    }

    #[test]
    fn test_global_uninstall_removes_artifacts() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            run_default_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();
            uninstall(
                true,
                false,
                false,
                false,
                false,
                false,
                InitContext::default(),
            )
            .unwrap();

            assert!(!claude_dir.join(RTK_MD).exists(), "RTK.md must be removed");
            let settings_content =
                fs::read_to_string(claude_dir.join(SETTINGS_JSON)).unwrap_or_default();
            assert!(
                !settings_content.contains(CLAUDE_HOOK_COMMAND),
                "hook entry must be removed from settings.json"
            );
        });
    }

    #[test]
    fn test_global_default_mode_idempotent() {
        let tmp = test_isolation::tempdir();
        // Events follow the ACTIVE pipeline, so the developer's own installed
        // pipelines (e.g. one with after_tool rules) would add PostToolUse and
        // break the rtk:default baseline this test asserts — pin the pipeline
        // load to an empty config root.
        crate::core::user_env::with_path(
            "RTK_CONFIG_DIR",
            Some(tmp.path().join("rtk-config")),
            || {
                with_claude_dir_override(&tmp, |claude_dir| {
                    run_default_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();
                    run_default_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();

                    let settings = fs::read_to_string(claude_dir.join(SETTINGS_JSON)).unwrap();
                    let count = settings.matches(CLAUDE_HOOK_COMMAND).count();
                    assert_eq!(
                        count, 1,
                        "rtk:default registers PreToolUse only — exactly one hook entry"
                    );
                });
            },
        );
    }

    #[test]
    fn test_local_init_no_hook() {
        let tmp = test_isolation::tempdir();
        let _entered = test_isolation::enter(tmp.path());

        let result = run_default_mode(false, PatchMode::Auto, None, InitContext::default());

        result.unwrap();
        assert!(
            tmp.path().join(CLAUDE_MD).exists(),
            "local CLAUDE.md must be created"
        );
        assert!(
            !tmp.path().join(SETTINGS_JSON).exists(),
            "settings.json must not be created for local init"
        );
    }

    #[test]
    fn test_global_hook_only_mode_creates_settings() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            run_hook_only_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();

            assert!(
                !claude_dir.join(RTK_MD).exists(),
                "RTK.md must NOT be created in hook-only mode"
            );
            let settings = fs::read_to_string(claude_dir.join(SETTINGS_JSON)).unwrap();
            assert!(
                settings.contains(CLAUDE_HOOK_COMMAND),
                "settings.json must contain hook command"
            );
        });
    }

    #[test]
    fn test_global_hook_only_mode_creates_missing_claude_dir() {
        let tmp = test_isolation::tempdir();
        with_missing_claude_dir_override(&tmp, |claude_dir| {
            run_hook_only_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();

            assert!(
                claude_dir.exists(),
                "missing Claude config dir must be created"
            );
            assert!(
                !claude_dir.join(RTK_MD).exists(),
                "RTK.md must NOT be created in hook-only mode"
            );
            let settings = fs::read_to_string(claude_dir.join(SETTINGS_JSON)).unwrap();
            assert!(
                settings.contains(CLAUDE_HOOK_COMMAND),
                "settings.json must contain hook command"
            );
        });
    }

    #[test]
    fn test_run_default_mode_dry_run_writes_nothing() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let dry = InitContext {
                dry_run: true,
                ..Default::default()
            };
            run_default_mode(true, PatchMode::Auto, None, dry).unwrap();

            assert!(
                !claude_dir.join(RTK_MD).exists(),
                "dry-run must not create RTK.md"
            );
            assert!(
                !claude_dir.join(CLAUDE_MD).exists(),
                "dry-run must not create CLAUDE.md"
            );
            assert!(
                !claude_dir.join(SETTINGS_JSON).exists(),
                "dry-run must not create settings.json"
            );
        });
    }

    #[test]
    fn test_run_default_mode_dry_run_does_not_create_missing_claude_dir() {
        let tmp = test_isolation::tempdir();
        with_missing_claude_dir_override(&tmp, |claude_dir| {
            let dry = InitContext {
                dry_run: true,
                ..Default::default()
            };
            run_default_mode(true, PatchMode::Auto, None, dry).unwrap();

            assert!(
                !claude_dir.exists(),
                "dry-run must not create missing Claude config dir"
            );
        });
    }

    #[test]
    fn test_uninstall_dry_run_preserves_artifacts() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            // Stage a real install first
            run_default_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();
            assert!(claude_dir.join(RTK_MD).exists());
            assert!(claude_dir.join(SETTINGS_JSON).exists());

            let settings_before = fs::read_to_string(claude_dir.join(SETTINGS_JSON)).unwrap();
            let rtk_md_before = fs::read_to_string(claude_dir.join(RTK_MD)).unwrap();

            // Dry-run uninstall
            let dry = InitContext {
                dry_run: true,
                ..Default::default()
            };
            uninstall(true, false, false, false, false, false, dry).unwrap();

            // Files must still exist with identical content
            assert!(
                claude_dir.join(RTK_MD).exists(),
                "dry-run uninstall must not remove RTK.md"
            );
            assert!(
                claude_dir.join(SETTINGS_JSON).exists(),
                "dry-run uninstall must not remove settings.json"
            );
            assert_eq!(
                fs::read_to_string(claude_dir.join(RTK_MD)).unwrap(),
                rtk_md_before,
                "dry-run uninstall must not modify RTK.md"
            );
            assert_eq!(
                fs::read_to_string(claude_dir.join(SETTINGS_JSON)).unwrap(),
                settings_before,
                "dry-run uninstall must not modify settings.json"
            );
        });
    }

    #[test]
    fn test_write_if_changed_switches_awareness_level() {
        let temp = test_isolation::tempdir();
        let rtk_md_path = temp.path().join("RTK.md");

        let default_ctx = InitContext::default();
        assert!(
            write_if_changed(
                &rtk_md_path,
                awareness_content(default_ctx.awareness),
                RTK_MD,
                default_ctx
            )
            .unwrap()
        );
        assert_eq!(
            fs::read_to_string(&rtk_md_path).unwrap(),
            RTK_AWARENESS_DEFAULT
        );

        let high_ctx = InitContext {
            awareness: AwarenessLevel::High,
            ..Default::default()
        };
        assert!(
            write_if_changed(
                &rtk_md_path,
                awareness_content(high_ctx.awareness),
                RTK_MD,
                high_ctx
            )
            .unwrap()
        );
        assert_eq!(
            fs::read_to_string(&rtk_md_path).unwrap(),
            RTK_AWARENESS_HIGH
        );

        assert!(
            !write_if_changed(
                &rtk_md_path,
                awareness_content(high_ctx.awareness),
                RTK_MD,
                high_ctx
            )
            .unwrap()
        );
    }

    #[test]
    fn test_claude_md_mode_creates_full_injection() {
        // Just verify RTK_INSTRUCTIONS constant has the right content
        assert!(RTK_INSTRUCTIONS.contains(RTK_BLOCK_START));
        assert!(RTK_INSTRUCTIONS.contains("rtk cargo test"));
        assert!(RTK_INSTRUCTIONS.contains(RTK_BLOCK_END));
        assert!(RTK_INSTRUCTIONS.len() > 4000);
    }
    #[test]
    fn test_resolve_claude_dir_prefers_rtk_override() {
        let result = resolve_claude_dir_from(
            Some(PathBuf::from("/custom/rtk-claude")),
            Some(PathBuf::from("/home/user")),
        )
        .unwrap();
        assert_eq!(result, PathBuf::from("/custom/rtk-claude"));
    }

    #[test]
    fn test_resolve_claude_dir_uses_claude_config_dir() {
        let result = resolve_claude_dir_from(
            Some(PathBuf::from("/custom/claude-config")),
            Some(PathBuf::from("/home/user")),
        )
        .unwrap();
        assert_eq!(result, PathBuf::from("/custom/claude-config"));
    }

    #[test]
    fn test_resolve_claude_dir_falls_back_to_home() {
        let result = resolve_claude_dir_from(None, Some(PathBuf::from("/home/user"))).unwrap();
        assert_eq!(result, PathBuf::from("/home/user/.claude"));
    }

    #[test]
    fn test_resolve_claude_dir_ignores_empty_overrides() {
        let empty =
            resolve_claude_dir_from(Some(PathBuf::new()), Some(PathBuf::from("/home/user")))
                .unwrap();
        assert_eq!(empty, PathBuf::from("/home/user/.claude"));
    }

    #[test]
    fn test_resolve_claude_dir_errors_without_home() {
        let err = resolve_claude_dir_from(None, None).unwrap_err();
        assert!(err.to_string().contains("Cannot determine Claude config"));
    }

    #[test]
    fn test_upgrade_from_claude_md_to_hook_mode() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            run_claude_md_mode(true, InitContext::default()).unwrap();
            let claude_md_content = fs::read_to_string(claude_dir.join(CLAUDE_MD)).unwrap();
            assert!(
                claude_md_content.contains(RTK_BLOCK_START),
                "pre-condition: old block must exist"
            );

            run_default_mode(true, PatchMode::Auto, None, InitContext::default()).unwrap();

            assert!(claude_dir.join(RTK_MD).exists(), "RTK.md must be created");
            let settings = fs::read_to_string(claude_dir.join(SETTINGS_JSON)).unwrap();
            assert!(
                settings.contains(CLAUDE_HOOK_COMMAND),
                "hook must be in settings.json after upgrade"
            );
        });
    }

    #[test]
    fn test_uninstall_integration_claude_md_only() {
        let (cleaned, did_remove) = remove_rtk_block(RTK_INSTRUCTIONS);
        assert!(did_remove, "remove_rtk_block must succeed for valid block");
        assert!(
            cleaned.trim().is_empty(),
            "CLAUDE.md with only RTK content should be empty after removal"
        );
    }

    #[test]
    fn test_claude_md_mode_refuses_malformed_block() {
        // Mirrors `copilot::tests::test_copilot_init_refuses_malformed_block`: a malformed
        // CLAUDE.md previously emitted a warning and exited 0, silently
        // skipping the OpenCode plugin step. The shared `write_rtk_block`
        // dispatcher now bails for both paths.
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let claude_md = claude_dir.join(CLAUDE_MD);
            let malformed = format!(
                "# Existing notes\n\n{}\nincomplete RTK block\n",
                RTK_BLOCK_START
            );
            fs::write(&claude_md, &malformed).unwrap();

            let result = run_claude_md_mode(true, InitContext::default());

            assert!(
                result.is_err(),
                "Malformed CLAUDE.md must cause a hard error, not silent skip"
            );

            let after = fs::read_to_string(&claude_md).unwrap();
            assert_eq!(after, malformed, "File must not be modified when malformed");
        });
    }

    #[test]
    fn test_binary_hook_registered_accepts_absolute_rtk_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(
            tmp.path().join(SETTINGS_JSON),
            r#"{
                "hooks": {
                    "PreToolUse": [{
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "/opt/homebrew/bin/rtk hook claude",
                            "timeout": 5
                        }]
                    }]
                }
            }"#,
        )
        .expect("write settings");

        assert!(binary_hook_registered(tmp.path()));
    }

    /// `C:/tools/RTK.EXE hook claude` runs rtk: the status probe behind
    /// `rtk gain` sees it, `rtk init -g` adds no second entry next to it, and
    /// uninstall removes it (#4898).
    #[test]
    fn test_upper_case_rtk_exe_hook_is_rtks_own() {
        let settings = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{ "type": "command", "command": "C:/tools/RTK.EXE hook claude" }]
                }]
            }
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join(SETTINGS_JSON), settings.to_string()).expect("write settings");
        assert!(binary_hook_registered(tmp.path()));

        let mut root = settings;
        assert!(hook_already_present(
            &root,
            PRE_TOOL_USE_KEY,
            CLAUDE_HOOK_COMMAND
        ));
        assert!(remove_hook_from_json(&mut root));
        assert!(!hook_already_present(
            &root,
            PRE_TOOL_USE_KEY,
            CLAUDE_HOOK_COMMAND
        ));
    }

    /// Writes a plugin install whose hooks/hooks.json runs `command`, and a
    /// settings.json that enables it when `enabled` is true.
    fn write_plugin_hook(claude_dir: &Path, command: &str, enabled: bool) {
        let install = claude_dir.join("plugins/cache/mkt/rtk-plugin/1.0.0");
        fs::create_dir_all(install.join("hooks")).expect("create plugin hooks dir");
        fs::write(
            install.join("hooks").join("hooks.json"),
            serde_json::json!({
                "hooks": {
                    "PreToolUse": [{
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": command }]
                    }]
                }
            })
            .to_string(),
        )
        .expect("write plugin hooks.json");
        fs::write(
            claude_dir.join("plugins").join("installed_plugins.json"),
            serde_json::json!({
                "version": 2,
                "plugins": {
                    "rtk-plugin@mkt": [{
                        "scope": "user",
                        "installPath": install.to_string_lossy(),
                        "version": "1.0.0"
                    }]
                }
            })
            .to_string(),
        )
        .expect("write installed_plugins.json");
        fs::write(
            claude_dir.join(SETTINGS_JSON),
            serde_json::json!({ "enabledPlugins": { "rtk-plugin@mkt": enabled } }).to_string(),
        )
        .expect("write settings");
    }

    #[test]
    fn test_hook_status_enabled_plugin_hook_is_ok() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            write_plugin_hook(claude_dir, "rtk hook claude", true);
            assert_eq!(
                hook_status(),
                crate::hooks::hook_check::HookStatus::Ok,
                "an enabled plugin running `rtk hook claude` is an installed hook"
            );
        });
    }

    #[test]
    fn test_hook_status_enabled_plugin_wrapped_hook_is_ok() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            write_plugin_hook(
                claude_dir,
                "\"${CLAUDE_PLUGIN_ROOT}/hooks/run.sh\" rtk hook claude",
                true,
            );
            assert_eq!(hook_status(), crate::hooks::hook_check::HookStatus::Ok);
        });
    }

    #[test]
    fn test_hook_status_disabled_plugin_hook_is_missing() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            write_plugin_hook(claude_dir, "rtk hook claude", false);
            assert_eq!(
                hook_status(),
                crate::hooks::hook_check::HookStatus::Missing,
                "a disabled plugin's hook does not run"
            );
        });
    }

    #[test]
    fn test_hook_status_plugin_with_other_hook_is_missing() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            write_plugin_hook(claude_dir, "rtk hook cursor", true);
            assert_eq!(hook_status(), crate::hooks::hook_check::HookStatus::Missing);
        });
    }

    #[test]
    fn test_plugin_hook_registered_reads_v1_install_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let install = tmp.path().join("plugin");
        fs::create_dir_all(install.join("hooks")).expect("create hooks dir");
        // Bare event map, without the "hooks" wrapper.
        fs::write(
            install.join("hooks").join("hooks.json"),
            r#"{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}"#,
        )
        .expect("write hooks.json");
        fs::create_dir_all(tmp.path().join("plugins")).expect("create plugins dir");
        fs::write(
            tmp.path().join("plugins").join("installed_plugins.json"),
            serde_json::json!({
                "version": 1,
                "plugins": { "p@m": { "installPath": install.to_string_lossy() } }
            })
            .to_string(),
        )
        .expect("write installed_plugins.json");
        let settings = serde_json::json!({ "enabledPlugins": { "p@m": true } });

        assert!(plugin_hook_registered(tmp.path(), &settings));
    }

    #[test]
    fn test_plugin_claude_hook_command_matching() {
        assert!(is_plugin_claude_hook_command("rtk hook claude"));
        assert!(is_plugin_claude_hook_command(
            "\"${CLAUDE_PLUGIN_ROOT}/hooks/run.sh\" /usr/local/bin/rtk hook claude"
        ));
        assert!(!is_plugin_claude_hook_command("run.sh rtk hook cursor"));
        assert!(!is_plugin_claude_hook_command("rtk hook claude --dry-run"));
        assert!(!is_plugin_claude_hook_command("not-rtk hook claude"));
    }

    #[test]
    fn test_hook_status_dangling_script_in_settings_is_missing() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            fs::write(
                claude_dir.join(SETTINGS_JSON),
                r#"{
                    "hooks": {
                        "PreToolUse": [{
                            "matcher": "Bash",
                            "hooks": [{
                                "type": "command",
                                "command": "~/.claude/hooks/rtk-rewrite.sh"
                            }]
                        }]
                    }
                }"#,
            )
            .expect("write settings");

            assert_eq!(
                hook_status(),
                crate::hooks::hook_check::HookStatus::Missing,
                "settings.json pointing at deleted rtk-rewrite.sh must report Missing"
            );
        });
    }

    #[test]
    fn test_hook_status_binary_hook_with_leftover_script_is_outdated() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let hooks_dir = claude_dir.join(HOOKS_SUBDIR);
            fs::create_dir_all(&hooks_dir).expect("create hooks dir");
            fs::write(
                hooks_dir.join(REWRITE_HOOK_FILE),
                format!(
                    "#!/usr/bin/env bash\n# rtk-hook-version: {}\n",
                    crate::hooks::hook_check::CURRENT_HOOK_VERSION
                ),
            )
            .expect("write leftover script");
            fs::write(
                claude_dir.join(SETTINGS_JSON),
                r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#,
            )
            .expect("write settings");

            assert_eq!(
                hook_status(),
                crate::hooks::hook_check::HookStatus::Outdated,
                "a leftover legacy script next to the binary hook means migration is unfinished"
            );
        });
    }

    #[test]
    fn test_hook_status_v4_script_in_settings_is_ok() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let hooks_dir = claude_dir.join(HOOKS_SUBDIR);
            fs::create_dir_all(&hooks_dir).expect("create hooks dir");
            fs::write(
                hooks_dir.join(REWRITE_HOOK_FILE),
                "#!/usr/bin/env bash\n# rtk-hook-version: 4\n",
            )
            .expect("write v4 script");
            fs::write(
                claude_dir.join(SETTINGS_JSON),
                r#"{
                    "hooks": {
                        "PreToolUse": [{
                            "matcher": "Bash",
                            "hooks": [{
                                "type": "command",
                                "command": "~/.claude/hooks/rtk-rewrite.sh"
                            }]
                        }]
                    }
                }"#,
            )
            .expect("write settings");

            assert_eq!(
                hook_status(),
                crate::hooks::hook_check::HookStatus::Ok,
                "registered v4 script must report Ok, not Outdated"
            );
        });
    }

    #[test]
    fn test_hook_status_post_tool_use_only_is_missing() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            fs::write(
                claude_dir.join(SETTINGS_JSON),
                r#"{
                    "hooks": {
                        "PostToolUse": [{
                            "matcher": "Bash",
                            "hooks": [{
                                "type": "command",
                                "command": "rtk hook claude"
                            }]
                        }]
                    }
                }"#,
            )
            .expect("write settings");

            assert_eq!(
                hook_status(),
                crate::hooks::hook_check::HookStatus::Missing,
                "PostToolUse-only entry must report Missing"
            );
        });
    }

    #[test]
    fn test_hook_status_unreadable_script_is_outdated() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let hook_path = claude_dir.join(HOOKS_SUBDIR).join(REWRITE_HOOK_FILE);
            fs::create_dir_all(hook_path.parent().unwrap()).expect("create hooks dir");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::write(&hook_path, "#!/usr/bin/env bash\n# rtk-hook-version: 4\n")
                    .expect("write script");
                let mut perms = fs::metadata(&hook_path).expect("meta").permissions();
                perms.set_mode(0o000);
                fs::set_permissions(&hook_path, perms.clone()).expect("chmod 000");

                // If running as root in a container, mode 000 is bypassed; fall back to
                // making the path a directory so read_to_string deterministically fails.
                if fs::read_to_string(&hook_path).is_ok() {
                    perms.set_mode(0o644);
                    let _ = fs::set_permissions(&hook_path, perms);
                    fs::remove_file(&hook_path).expect("remove file");
                    fs::create_dir_all(&hook_path).expect("create dir at hook_path");
                    assert_eq!(
                        hook_status(),
                        crate::hooks::hook_check::HookStatus::Outdated,
                        "unreadable hook path must report Outdated"
                    );
                    return;
                }

                let status = hook_status();
                perms.set_mode(0o644);
                fs::set_permissions(&hook_path, perms).expect("restore chmod 644");
                assert_eq!(
                    status,
                    crate::hooks::hook_check::HookStatus::Outdated,
                    "unreadable script file must report Outdated"
                );
            }

            #[cfg(not(unix))]
            {
                // On non-Unix, a directory at `hook_path` makes `exists()` true and `read_to_string()` Err.
                fs::create_dir_all(&hook_path).expect("create dir at hook_path");
                assert_eq!(
                    hook_status(),
                    crate::hooks::hook_check::HookStatus::Outdated,
                    "unreadable hook path must report Outdated"
                );
            }
        });
    }

    #[test]
    fn test_claude_hooks_reject_user_commands_mentioning_rtk_rewrite() {
        let non_invocations = [
            "echo rtk-rewrite.sh",
            "/custom/rtk-rewrite.sh.backup",
            "python3 /custom/audit.py --label rtk-rewrite.sh",
            "audit.sh --mirror ~/.claude/hooks/rtk-rewrite.sh",
            "~/.claude/hooks/rtk-rewrite.sh && logger -t audit done",
            "~/.claude/hooks/rtk-rewrite.sh | tee -a /tmp/audit.log",
            "~/.claude/hooks/rtk-rewrite.sh --flag",
            "/custom/my-rtk-rewrite.sh",
        ];

        for cmd in non_invocations {
            let json = serde_json::json!({
                "hooks": {
                    PRE_TOOL_USE_KEY: [{
                        "matcher": "Bash",
                        "hooks": [{"type": "command", "command": cmd}]
                    }]
                }
            });
            assert!(
                !hook_already_present(&json, PRE_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND),
                "must not claim '{cmd}' is already present"
            );
            assert!(
                rtk_hook_matchers(&json, PRE_TOOL_USE_KEY).is_empty(),
                "rtk_hook_matchers must not cover '{cmd}'"
            );

            let mut json_clone = json.clone();
            assert!(
                !remove_hook_from_json(&mut json_clone),
                "must not remove '{cmd}' during uninstall"
            );
            assert_eq!(json_clone, json, "json must remain unchanged for '{cmd}'");

            let mut json_clone2 = json.clone();
            assert!(
                !remove_legacy_hook_entries_from_json(&mut json_clone2),
                "must not strip '{cmd}' during legacy migration"
            );
            assert_eq!(json_clone2, json, "json must remain unchanged for '{cmd}'");
        }

        let valid_invocations = [
            "~/.claude/hooks/rtk-rewrite.sh",
            "/path/to/rtk-rewrite.sh",
            "./hooks/rtk-rewrite.sh",
        ];

        for cmd in valid_invocations {
            let json = serde_json::json!({
                "hooks": {
                    PRE_TOOL_USE_KEY: [{
                        "matcher": "Bash",
                        "hooks": [{"type": "command", "command": cmd}]
                    }]
                }
            });
            assert!(
                hook_already_present(&json, PRE_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND),
                "must detect '{cmd}' as existing hook"
            );
            assert_eq!(
                rtk_hook_matchers(&json, PRE_TOOL_USE_KEY),
                vec!["Bash".to_string()],
                "rtk_hook_matchers must cover '{cmd}'"
            );

            let mut json_clone = json.clone();
            assert!(
                remove_hook_from_json(&mut json_clone),
                "must remove '{cmd}' during uninstall"
            );

            let mut json_clone2 = json.clone();
            assert!(
                remove_legacy_hook_entries_from_json(&mut json_clone2),
                "must strip '{cmd}' during legacy migration"
            );
        }
    }

    #[test]
    fn test_claude_install_and_uninstall_preserves_user_hooks_mentioning_rtk_rewrite() {
        let tmp = test_isolation::tempdir();
        with_claude_dir_override(&tmp, |claude_dir| {
            let settings = claude_dir.join(SETTINGS_JSON);
            let user_hook = "python3 /custom/audit.py --label rtk-rewrite.sh";
            let seeded = serde_json::json!({
                "hooks": {
                    PRE_TOOL_USE_KEY: [{
                        "matcher": "Bash",
                        "hooks": [{"type": "command", "command": user_hook}]
                    }]
                }
            });
            fs::write(
                &settings,
                serde_json::to_string_pretty(&seeded).expect("serialize settings"),
            )
            .expect("write settings");

            // Install should not skip claiming "already present", but successfully patch
            let patch_result = patch_settings_json_command(
                CLAUDE_HOOK_COMMAND,
                PatchMode::Auto,
                false,
                InitContext::default(),
                HookInstallScope::UserGlobal,
            )
            .expect("patch settings");
            assert_eq!(patch_result, PatchResult::Patched);

            let after_install: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&settings).expect("read settings"))
                    .expect("parse settings");
            let pre_hooks = after_install["hooks"][PRE_TOOL_USE_KEY]
                .as_array()
                .expect("pre hooks array");
            let commands: Vec<&str> = pre_hooks
                .iter()
                .filter_map(|e| e.get("hooks")?.as_array())
                .flatten()
                .filter_map(|h| h.get("command")?.as_str())
                .collect();
            assert!(commands.contains(&user_hook));
            assert!(commands.contains(&CLAUDE_HOOK_COMMAND));

            // Uninstall should remove only RTK hook, leaving user hook
            assert_eq!(
                remove_settings_entries(InitContext::default()).expect("remove settings"),
                SettingsRemoval {
                    hook: true,
                    proxy_base_url: false
                }
            );

            let after_uninstall: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&settings).expect("read settings"))
                    .expect("parse settings");
            let remaining_commands: Vec<&str> = after_uninstall["hooks"][PRE_TOOL_USE_KEY]
                .as_array()
                .expect("pre hooks array")
                .iter()
                .filter_map(|e| e.get("hooks")?.as_array())
                .flatten()
                .filter_map(|h| h.get("command")?.as_str())
                .collect();
            assert_eq!(remaining_commands, vec![user_hook]);
        });
    }
}
