//! ZCode runs synchronous process hooks from `hooks.events` in its runtime config.

use super::{
    InitContext, Written, ensure_parent_dir, print_dry_run_footer, read_json_file,
    resolve_home_subdir, update_json_file,
};
use crate::core::user_dirs;
use crate::hooks::constants::PRE_TOOL_USE_KEY;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn config_path(global: bool) -> Result<PathBuf> {
    if global {
        resolve_home_subdir(".zcode/cli/config.json")
    } else {
        Ok(user_dirs::current_dir()
            .context("Cannot determine project directory")?
            .join(".zcode/config.json"))
    }
}

fn is_rtk(hook: &Value) -> bool {
    hook["type"] == "process"
        && hook["command"] == "rtk"
        && hook["args"] == json!(["hook", "zcode"])
}

fn bash_hook(groups: &[Value]) -> Option<&Value> {
    groups
        .iter()
        .filter(|group| group["matcher"] == "Bash")
        .filter_map(|group| group["hooks"].as_array())
        .flatten()
        .find(|hook| is_rtk(hook))
}

pub fn is_configured() -> bool {
    [true, false]
        .into_iter()
        .filter_map(|global| config_path(global).ok())
        .filter_map(|path| read_json_file(&path).ok().flatten())
        .any(|root| {
            root["hooks"]["enabled"] == true
                && root["hooks"]["events"][PRE_TOOL_USE_KEY]
                    .as_array()
                    .and_then(|groups| bash_hook(groups))
                    .is_some_and(|hook| hook["enabled"] != false)
        })
}

fn install(root: &mut Value) -> Result<bool> {
    let hooks = root
        .as_object_mut()
        .context("ZCode config must be an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("hooks must be an object")?;
    // Enabling this source activates every event, including unrelated hooks.
    match hooks.get("enabled") {
        Some(Value::Bool(true)) => {}
        None if hooks
            .get("events")
            .is_none_or(|v| v.as_object().is_some_and(|events| events.is_empty())) =>
        {
            hooks.insert("enabled".into(), Value::Bool(true));
        }
        _ => anyhow::bail!(
            "Review existing ZCode hooks and set hooks.enabled to true before installing RTK"
        ),
    }
    let groups = hooks
        .entry("events")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("hooks.events must be an object")?
        .entry(PRE_TOOL_USE_KEY)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("hooks.events.PreToolUse must be an array")?;
    if let Some(hook) = bash_hook(groups) {
        ensure!(
            hook["enabled"] != false,
            "The ZCode RTK hook is disabled; enable it in the config first"
        );
        return Ok(false);
    }
    groups.push(json!({
        "matcher": "Bash",
        "hooks": [{"type": "process", "command": "rtk", "args": ["hook", "zcode"]}]
    }));
    Ok(true)
}

fn remove(root: &mut Value) -> bool {
    root.pointer_mut("/hooks/events/PreToolUse")
        .and_then(Value::as_array_mut)
        .is_some_and(|groups| {
            super::remove_owned_entries(groups, super::HookEntries::Grouped, is_rtk)
        })
}

fn save(path: &Path, root: &Value, ctx: InitContext, action: &str) -> Result<()> {
    if !ctx.dry_run {
        ensure_parent_dir(path)?;
    }
    update_json_file(
        path,
        root,
        ctx,
        "ZCode config",
        &format!("[dry-run] would {action} ZCode hook: {}", path.display()),
        false,
        Written::Backup,
    )
}

pub fn run_zcode_mode(global: bool, ctx: InitContext) -> Result<()> {
    let path = config_path(global)?;
    let mut root = read_json_file(&path)?.unwrap_or_else(|| json!({}));
    let changed = install(&mut root)
        .with_context(|| format!("Cannot install ZCode hook in {}", path.display()))?;
    if changed {
        save(&path, &root, ctx, "install")?;
    }
    if ctx.dry_run {
        print_dry_run_footer();
    } else {
        let status = if changed {
            "installed"
        } else {
            "already present"
        };
        println!("RTK ZCode hook {status}: {}", path.display());
        if !global {
            println!(
                "Review and trust the project hook in ZCode before use: zcode hooks trust review --workspace . --json"
            );
        }
        println!("Restart ZCode. Test with: git status");
    }
    Ok(())
}

pub fn uninstall_zcode(global: bool, ctx: InitContext) -> Result<()> {
    let path = config_path(global)?;
    let Some(mut root) = read_json_file(&path)? else {
        return Ok(());
    };
    if remove(&mut root) {
        save(&path, &root, ctx, "uninstall")?;
        if !ctx.dry_run {
            println!("RTK uninstalled from ZCode: {}", path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_isolation;

    #[test]
    fn zcode_lifecycle_is_scoped_idempotent_and_respects_dry_run() {
        let tmp = test_isolation::tempdir();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        test_isolation::with_root(&home, || {
            let _entered = test_isolation::enter(&project);
            let ctx = InitContext::default();
            let dry = InitContext {
                dry_run: true,
                ..ctx
            };
            for (global, path) in [
                (true, home.join(".zcode/cli/config.json")),
                (false, project.join(".zcode/config.json")),
            ] {
                run_zcode_mode(global, dry).unwrap();
                assert!(!path.exists());
                run_zcode_mode(global, ctx).unwrap();
                run_zcode_mode(global, ctx).unwrap();
                assert_eq!(
                    read_json_file(&path).unwrap().unwrap(),
                    json!({
                        "hooks": {"enabled": true, "events": {"PreToolUse": [{
                            "matcher":"Bash", "hooks":[{"type":"process","command":"rtk","args":["hook","zcode"]}]
                        }]}}
                    })
                );
                assert!(!super::super::backup_path_for(&path).exists());
                uninstall_zcode(global, dry).unwrap();
                assert_eq!(crate::hooks::hook_check::configured_agents(), ["zcode"]);
                uninstall_zcode(global, ctx).unwrap();
                uninstall_zcode(global, ctx).unwrap();
                assert!(!is_configured());
            }
        });
    }

    #[test]
    fn zcode_preserves_other_settings_and_hooks_in_the_same_group() {
        let other = json!({"type":"process","command":"rtk","args":["hook","other"]});
        let mut root = json!({"permission":{"mode":"build"}, "hooks":{"enabled":true,
            "events":{"Stop":[],"PreToolUse":[{"matcher":"Read","hooks":[other]}]}}});
        let original = root.clone();
        assert!(install(&mut root).unwrap());
        assert!(!install(&mut root).unwrap());
        assert!(remove(&mut root));
        assert_eq!(root, original);
        install(&mut root).unwrap();
        let group = &mut root["hooks"]["events"][PRE_TOOL_USE_KEY][1];
        group["hooks"].as_array_mut().unwrap().push(other.clone());
        assert!(remove(&mut root));
        assert_eq!(
            root["hooks"]["events"][PRE_TOOL_USE_KEY][1]["hooks"],
            json!([other])
        );
    }

    #[test]
    fn zcode_rejects_malformed_or_dormant_hooks() {
        for mut root in [
            json!([]),
            json!({"hooks": false}),
            json!({"hooks":{"enabled":false}}),
            json!({"hooks":{"events":{"Stop":[{"hooks":[{"type":"command","command":"existing"}]}]}}}),
            json!({"hooks":{"enabled":true,"events":{"PreToolUse":{}}}}),
        ] {
            assert!(install(&mut root).is_err());
        }
    }
}
