//! ZCode agent: hook install/uninstall helpers.
//!
//! ZCode is a Claude Code-compatible coding agent: its PreToolUse hook
//! protocol is identical to Claude's, so the same hook command is registered —
//! the differences are where the config lives (`~/.zcode/cli/config.json` or
//! `<project>/.zcode/config.json`), the top-level `hooks.enabled` gate ZCode
//! requires before it reads config-file hooks at all, and the `hooks.events`
//! wrapper: ZCode's config schema is strict about unknown keys under `hooks`,
//! so event arrays must live under `hooks.events` — a flat `hooks.PreToolUse`
//! would make ZCode silently discard the entire user config.

use super::*;
use crate::core::user_dirs;
use crate::hooks::constants::{
    CLAUDE_PRE_MATCHER, PRE_TOOL_USE_KEY, ZCODE_CONFIG_JSON, ZCODE_DIR, ZCODE_HOOK_COMMAND,
    ZCODE_LOCAL_DIR,
};

/// Resolve ZCode's global config directory: `~/.zcode/cli`.
fn resolve_zcode_dir() -> Result<PathBuf> {
    user_dirs::home()
        .map(|home| home.join(ZCODE_DIR))
        .context("Cannot determine ZCode config directory. Set $HOME.")
}

/// True when an array of PreToolUse matcher entries contains an RTK
/// (Claude-protocol) hook command.
fn pre_tool_use_has_rtk(entries: &[serde_json::Value]) -> bool {
    entries
        .iter()
        .filter_map(|e| e.get("hooks").and_then(|h| h.as_array()))
        .flatten()
        .any(|hook| {
            is_command_hook(hook, |cmd| {
                cmd == ZCODE_HOOK_COMMAND
                    || is_claude_hook_command(cmd)
                    || is_legacy_rewrite_hook(cmd)
            })
        })
}

/// True when the RTK PreToolUse hook is in the correct `hooks.events`
/// location.
fn zcode_hook_installed(root: &serde_json::Value) -> bool {
    root.get("hooks")
        .and_then(|h| h.get("events"))
        .and_then(|e| e.get(PRE_TOOL_USE_KEY))
        .and_then(|p| p.as_array())
        .is_some_and(|a| pre_tool_use_has_rtk(a))
}

/// Insert the RTK PreToolUse entry into a ZCode config, ensuring the
/// `hooks` object and its `enabled` gate exist. Returns true if modified.
fn patch_zcode_config(path: &Path, ctx: InitContext) -> Result<bool> {
    let mut root = read_json_file(path)?.unwrap_or_else(|| serde_json::json!({}));

    if zcode_hook_installed(&root) {
        return Ok(false);
    }

    insert_zcode_hook_entry(&mut root)?;

    update_json_file(
        path,
        &root,
        ctx,
        "ZCode config.json",
        &format!("[dry-run] would patch ZCode config: {}", path.display()),
        true,
        Written::Backup,
    )?;
    Ok(true)
}

/// Ensure `hooks.enabled` and the RTK PreToolUse matcher entry under
/// `hooks.events`. Event arrays must live there — a flat `hooks.PreToolUse`
/// is an unknown key in ZCode's strict config schema and would make ZCode
/// silently discard the entire user config.
fn insert_zcode_hook_entry(root: &mut serde_json::Value) -> Result<()> {
    if zcode_hook_installed(root) {
        return Ok(());
    }
    let hooks = root
        .as_object_mut()
        .context("ZCode config root is not an object")?
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("ZCode config `hooks` is not an object")?;
    // ZCode only reads config-file hooks when the gate is explicitly on.
    hooks.insert("enabled".into(), serde_json::json!(true));

    let pre_tool_use = hooks
        .entry("events")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("ZCode config `hooks.events` is not an object")?
        .entry(PRE_TOOL_USE_KEY)
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .context("ZCode config hooks.events.PreToolUse value is not an array")?;

    // Reuse an existing Bash matcher group if one exists so we don't trample
    // user-supplied hooks on the same matcher.
    for entry in pre_tool_use.iter_mut() {
        let matcher = entry
            .get("matcher")
            .and_then(|m| m.as_str())
            .unwrap_or_default();
        if matcher == CLAUDE_PRE_MATCHER
            && let Some(hook_array) = entry.get_mut("hooks").and_then(|h| h.as_array_mut())
        {
            hook_array.push(serde_json::json!({
                "type": "command",
                "command": ZCODE_HOOK_COMMAND
            }));
            return Ok(());
        }
    }

    pre_tool_use.push(serde_json::json!({
        "matcher": CLAUDE_PRE_MATCHER,
        "hooks": [
            { "type": "command", "command": ZCODE_HOOK_COMMAND }
        ]
    }));
    Ok(())
}

/// Install the ZCode PreToolUse hook.
///
/// - Global (`-g`): `~/.zcode/cli/config.json`.
/// - Project: `<cwd>/.zcode/config.json` so the hook can be committed.
pub fn run_zcode_mode(global: bool, ctx: InitContext) -> Result<()> {
    let InitContext { dry_run, .. } = ctx;

    let config_path = if global {
        resolve_zcode_dir()?.join(ZCODE_CONFIG_JSON)
    } else {
        user_dirs::current_dir()
            .context("Failed to read current directory")?
            .join(ZCODE_LOCAL_DIR)
            .join(ZCODE_CONFIG_JSON)
    };

    if !dry_run
        && let Some(parent) = config_path.parent()
    {
        fs::create_dir_all(parent).with_context(|| {
            format!("Failed to create ZCode config directory: {}", parent.display())
        })?;
    }

    let patched = patch_zcode_config(&config_path, ctx)?;

    if dry_run {
        print_dry_run_footer();
    } else {
        let scope = if global { "global" } else { "project" };
        println!("\nZCode hook registered ({scope}).\n");
        println!("  Command:    {}", ZCODE_HOOK_COMMAND);
        println!("  Config:     {}", config_path.display());
        if patched {
            println!("  RTK PreToolUse entry added (hooks.enabled = true)");
        } else {
            println!("  RTK PreToolUse entry already present");
        }
        println!("  Restart ZCode. Test with: git status\n");
    }

    Ok(())
}

/// Strip RTK hook entries from one ZCode config file, preserving everything
/// else (including `hooks.enabled` and other agents' hooks). Returns true if
/// the file held an RTK entry.
fn remove_zcode_hook_from_file(path: &Path, ctx: InitContext) -> Result<bool> {
    let mut root = match read_json_file(path)? {
        Some(v) => v,
        None => return Ok(false),
    };

    if !remove_zcode_hook_from_json(&mut root) {
        return Ok(false);
    }

    update_json_file(
        path,
        &root,
        ctx,
        "ZCode config.json",
        &format!(
            "[dry-run] would remove RTK entry from {}",
            path.display()
        ),
        true,
        Written::Line(format!("Removed RTK hook from {}", path.display())),
    )?;
    Ok(true)
}

/// Remove RTK entries from a ZCode config's hooks.events object.
fn remove_zcode_hook_from_json(root: &mut serde_json::Value) -> bool {
    let Some(pre_tool_use) = root
        .get_mut("hooks")
        .and_then(|h| h.get_mut("events"))
        .and_then(|e| e.get_mut(PRE_TOOL_USE_KEY))
        .and_then(|p| p.as_array_mut())
    else {
        return false;
    };

    let mut modified = false;
    for entry in pre_tool_use.iter_mut() {
        if let Some(hook_arr) = entry.get_mut("hooks").and_then(|h| h.as_array_mut()) {
            let original = hook_arr.len();
            hook_arr.retain(|hook| {
                hook.get("command")
                    .and_then(|c| c.as_str())
                    .is_none_or(|cmd| cmd != ZCODE_HOOK_COMMAND)
            });
            if hook_arr.len() < original {
                modified = true;
            }
        }
    }

    // Drop matcher entries that lost all their hooks, and the PreToolUse key
    // once empty. `hooks.enabled` and sibling keys stay untouched.
    let before = pre_tool_use.len();
    pre_tool_use.retain(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .is_none_or(|a| !a.is_empty())
    });
    if pre_tool_use.len() < before {
        modified = true;
    }
    if pre_tool_use.is_empty()
        && let Some(events) = root
            .get_mut("hooks")
            .and_then(|h| h.get_mut("events"))
            .and_then(|e| e.as_object_mut())
    {
        events.remove(PRE_TOOL_USE_KEY);
        // Drop the events wrapper too when nothing else uses it.
        if events.is_empty()
            && let Some(hooks) = root.get_mut("hooks").and_then(|h| h.as_object_mut())
        {
            hooks.remove("events");
        }
    }

    modified
}

/// Uninstall ZCode integration: strip RTK hook entries from the global and the
/// project-local ZCode config, preserving all other content.
pub fn uninstall_zcode(ctx: InitContext) -> Result<()> {
    let InitContext { dry_run, .. } = ctx;
    let mut targets = Vec::new();
    if let Ok(dir) = resolve_zcode_dir() {
        targets.push(dir.join(ZCODE_CONFIG_JSON));
    }
    if let Ok(cwd) = user_dirs::current_dir() {
        targets.push(cwd.join(ZCODE_LOCAL_DIR).join(ZCODE_CONFIG_JSON));
    }

    let mut removed = Vec::new();
    for path in targets {
        if remove_zcode_hook_from_file(&path, ctx)? {
            removed.push(path.display().to_string());
        }
    }

    if removed.is_empty() {
        println!("RTK ZCode support was not installed (nothing to remove)");
    } else {
        let header = if dry_run {
            "[dry-run] would uninstall RTK for ZCode:"
        } else {
            "RTK uninstalled for ZCode:"
        };
        println!("{}", header);
        for item in removed {
            println!("  - {}", item);
        }
    }

    if dry_run {
        print_dry_run_footer();
    }
    Ok(())
}

/// Returns true when the ZCode RTK hook is configured (global or project).
pub fn is_configured() -> bool {
    let mut candidates = Vec::new();
    if let Ok(dir) = resolve_zcode_dir() {
        candidates.push(dir.join(ZCODE_CONFIG_JSON));
    }
    if let Ok(cwd) = user_dirs::current_dir() {
        candidates.push(cwd.join(ZCODE_LOCAL_DIR).join(ZCODE_CONFIG_JSON));
    }
    candidates.into_iter().any(|path| {
        fs::read_to_string(&path)
            .ok()
            .and_then(|content| from_json_str::<serde_json::Value>(&content).ok())
            .is_some_and(|root| zcode_enabled(&root) && zcode_hook_installed(&root))
    })
}

/// ZCode only runs config-file hooks when `hooks.enabled` is true.
fn zcode_enabled(root: &serde_json::Value) -> bool {
    root.get("hooks")
        .and_then(|h| h.get("enabled"))
        .and_then(|e| e.as_bool())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_insert_zcode_hook_entry_empty() {
        let mut root = serde_json::json!({"model": "x"});
        insert_zcode_hook_entry(&mut root).unwrap();
        assert_eq!(root["model"], "x");
        assert_eq!(root["hooks"]["enabled"], true);
        let pre = root["hooks"]["events"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0]["matcher"], CLAUDE_PRE_MATCHER);
        assert_eq!(pre[0]["hooks"][0]["command"], ZCODE_HOOK_COMMAND);
    }

    #[test]
    fn test_insert_zcode_hook_entry_is_idempotent() {
        let mut root = serde_json::json!({});
        insert_zcode_hook_entry(&mut root).unwrap();
        insert_zcode_hook_entry(&mut root).unwrap();
        let pre = root["hooks"]["events"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 1, "install must not duplicate the entry");
        let hooks = pre[0]["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 1);
    }

    #[test]
    fn test_insert_zcode_hook_entry_reuses_bash_group() {
        let mut root = serde_json::json!({
            "hooks": {
                "enabled": true,
                "events": {
                    "PreToolUse": [{
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": "echo user-hook" }]
                    }]
                }
            }
        });
        insert_zcode_hook_entry(&mut root).unwrap();
        let pre = root["hooks"]["events"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 1, "must not duplicate the matcher entry");
        let hooks = pre[0]["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[0]["command"], "echo user-hook");
        assert_eq!(hooks[1]["command"], ZCODE_HOOK_COMMAND);
    }

    #[test]
    fn test_remove_zcode_hook_preserves_other_content() {
        let mut root = serde_json::json!({
            "model": "custom",
            "hooks": {
                "enabled": true,
                "events": {
                    "PreToolUse": [{
                        "matcher": "Bash",
                        "hooks": [
                            { "type": "command", "command": "echo user-hook" },
                            { "type": "command", "command": ZCODE_HOOK_COMMAND }
                        ]
                    }]
                }
            }
        });
        assert!(remove_zcode_hook_from_json(&mut root));
        assert_eq!(root["model"], "custom");
        assert_eq!(root["hooks"]["enabled"], true);
        let hooks = root["hooks"]["events"]["PreToolUse"][0]["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["command"], "echo user-hook");
    }

    #[test]
    fn test_remove_zcode_hook_drops_empty_key_keeps_enabled() {
        let mut root = serde_json::json!({
            "hooks": {
                "enabled": true,
                "events": {
                    "PreToolUse": [{
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": ZCODE_HOOK_COMMAND }]
                    }]
                }
            }
        });
        assert!(remove_zcode_hook_from_json(&mut root));
        assert!(root["hooks"]["events"].get("PreToolUse").is_none());
        assert_eq!(root["hooks"]["enabled"], true);
    }

    #[test]
    fn test_zcode_enabled_gate() {
        let off = serde_json::json!({"hooks": {"enabled": false}});
        assert!(!zcode_enabled(&off));
        let missing = serde_json::json!({"hooks": {"PreToolUse": []}});
        assert!(!zcode_enabled(&missing));
        let on = serde_json::json!({"hooks": {"enabled": true}});
        assert!(zcode_enabled(&on));
    }
}
