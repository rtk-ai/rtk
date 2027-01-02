//! Wissetty agent: install/uninstall the RTK PreToolUse entry in `hooks.json`.

use super::*;
use crate::core::user_dirs;
use crate::hooks::constants::{
    HOOKS_JSON, PRE_TOOL_USE_KEY, WISSETTY_CONFIG_ENV, WISSETTY_DIR, WISSETTY_HOOK_COMMAND,
    WISSETTY_SHELL_MATCHER,
};

/// Wissetty's user directory: `$WISSETTY_CONFIG`, else `~/.wissetty`.
pub(super) fn resolve_wissetty_dir() -> Result<PathBuf> {
    resolve_config_dir(
        user_dirs::env_path(WISSETTY_CONFIG_ENV),
        user_dirs::home(),
        WISSETTY_DIR,
        "Cannot determine Wissetty config directory. Set $WISSETTY_CONFIG or $HOME.",
    )
}

fn wissetty_hooks_path(global: bool) -> Result<PathBuf> {
    let dir = if global {
        resolve_wissetty_dir()?
    } else {
        user_dirs::in_working_dir(WISSETTY_DIR)
    };
    Ok(dir.join(HOOKS_JSON))
}

/// Whether `group` runs for Wissetty's `shell` tool. Tool names ignore case and
/// `Bash` is an alias. A regular expression counts as *not* covering it, so an
/// install adds an entry that fires rather than skipping one that never would.
fn covers_shell(group: &serde_json::Value) -> bool {
    match group.get("matcher") {
        None | Some(serde_json::Value::Null) => true,
        Some(matcher) => matcher.as_str().is_some_and(|matcher| {
            matches!(matcher.trim(), "" | "*")
                || matcher.split(['|', ',']).map(str::trim).any(|tool| {
                    tool.eq_ignore_ascii_case(WISSETTY_SHELL_MATCHER)
                        || tool.eq_ignore_ascii_case("bash")
                })
        }),
    }
}

fn is_wissetty_hook_entry(hook: &serde_json::Value) -> bool {
    is_command_hook(hook, |command| {
        crate::hooks::is_rtk_hook_command(command, "wissetty")
    })
}

fn wissetty_hook_already_present(root: &serde_json::Value) -> bool {
    hook_present(
        root,
        PRE_TOOL_USE_KEY,
        HookEntries::Grouped,
        covers_shell,
        is_wissetty_hook_entry,
    )
}

fn patch_wissetty_hooks_json(path: &Path, ctx: InitContext) -> Result<bool> {
    let mut root = read_json_file(path)?.unwrap_or_else(|| serde_json::json!({}));
    if wissetty_hook_already_present(&root) {
        return Ok(false);
    }

    append_hook_entry(
        &mut root,
        PRE_TOOL_USE_KEY,
        serde_json::json!({
            "matcher": WISSETTY_SHELL_MATCHER,
            "hooks": [{"type": "command", "command": WISSETTY_HOOK_COMMAND, "timeout": 30}]
        }),
    )
    .with_context(|| format!("Failed to patch {}", path.display()))?;

    if !ctx.dry_run
        && let Some(dir) = path.parent()
    {
        fs::create_dir_all(dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    }
    update_json_file(
        path,
        &root,
        ctx,
        "Wissetty hooks.json",
        &format!(
            "[dry-run] would patch Wissetty hooks.json: {}",
            path.display()
        ),
        true,
        Written::Backup,
    )?;
    Ok(true)
}

/// Install Wissetty's native PreToolUse hook in the project or user configuration.
pub fn run_wissetty_mode(global: bool, ctx: InitContext) -> Result<()> {
    let path = wissetty_hooks_path(global)?;
    let patched = patch_wissetty_hooks_json(&path, ctx)?;

    if ctx.dry_run {
        print_dry_run_footer();
        return Ok(());
    }

    let scope = if global { "global" } else { "project" };
    let status = if patched { "added" } else { "already present" };
    println!("\nWissetty hook registered ({scope}).\n");
    println!("  Command:    {WISSETTY_HOOK_COMMAND}");
    println!("  hooks.json: {}", path.display());
    println!("  RTK PreToolUse entry {status}");
    if !global {
        println!("  Wissetty asks you to trust project hooks at its next start.");
    }
    println!("  Restart Wissetty. Test with: git status\n");
    Ok(())
}

fn remove_from_wissetty_hooks_json(path: &Path, ctx: InitContext) -> Result<bool> {
    let Some(mut root) = read_json_file(path)? else {
        return Ok(false);
    };
    if !remove_hook_entries(
        &mut root,
        PRE_TOOL_USE_KEY,
        HookEntries::Grouped,
        is_wissetty_hook_entry,
    ) {
        return Ok(false);
    }
    update_json_file(
        path,
        &root,
        ctx,
        "Wissetty hooks.json",
        &format!(
            "[dry-run] would remove RTK entry from Wissetty hooks.json: {}",
            path.display()
        ),
        false,
        Written::Backup,
    )?;
    Ok(true)
}

/// Remove RTK's entry from the project or user configuration of Wissetty.
pub fn uninstall_wissetty_mode(global: bool, ctx: InitContext) -> Result<()> {
    let path = wissetty_hooks_path(global)?;
    if !remove_from_wissetty_hooks_json(&path, ctx)? {
        println!("RTK Wissetty support was not installed (nothing to remove)");
    } else if !ctx.dry_run {
        println!("RTK uninstalled (Wissetty):");
        println!("  - Wissetty hooks.json: {}", path.display());
    }

    if ctx.dry_run {
        print_dry_run_footer();
    }
    Ok(())
}

/// Returns true if the RTK hook is configured for Wissetty (project or global).
pub fn is_configured() -> bool {
    [false, true].into_iter().any(|global| {
        wissetty_hooks_path(global)
            .and_then(|path| read_json_file(&path))
            .is_ok_and(|root| root.is_some_and(|root| wissetty_hook_already_present(&root)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write(content: &str) -> (TempDir, PathBuf) {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join(HOOKS_JSON);
        fs::write(&path, content).unwrap();
        (temp, path)
    }

    fn read(path: &Path) -> serde_json::Value {
        read_json_file(path).unwrap().unwrap()
    }

    fn with_matcher(matcher: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"hooks": {"PreToolUse": [{
            "matcher": matcher,
            "hooks": [{"type": "command", "command": "/usr/local/bin/rtk hook wissetty"}]
        }]}})
    }

    #[test]
    fn install_creates_the_file_once() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join(WISSETTY_DIR).join(HOOKS_JSON);

        assert!(patch_wissetty_hooks_json(&path, InitContext::default()).unwrap());
        assert!(!patch_wissetty_hooks_json(&path, InitContext::default()).unwrap());

        assert_eq!(
            read(&path),
            serde_json::json!({"hooks": {"PreToolUse": [{
                "matcher": "shell",
                "hooks": [{"type": "command", "command": "rtk hook wissetty", "timeout": 30}]
            }]}})
        );
        assert!(!backup_path_for(&path).exists());
    }

    #[test]
    fn install_and_uninstall_keep_other_configuration() {
        let original = serde_json::json!({
            "note": "mine",
            "hooks": {
                "PreToolUse": [{"matcher": "shell", "hooks": [
                    {"type": "command", "command": "./check.sh"}
                ]}],
                "Stop": [{"hooks": [{"type": "command", "command": "./stop.sh"}]}]
            }
        });
        // A BOM, as Windows editors write it.
        let (_temp, path) = write(&format!("\u{feff}{original}"));

        assert!(patch_wissetty_hooks_json(&path, InitContext::default()).unwrap());
        assert!(wissetty_hook_already_present(&read(&path)));
        assert_eq!(read(&backup_path_for(&path)), original);

        assert!(remove_from_wissetty_hooks_json(&path, InitContext::default()).unwrap());
        assert_eq!(read(&path), original);
        assert!(!remove_from_wissetty_hooks_json(&path, InitContext::default()).unwrap());
    }

    #[test]
    fn dry_run_writes_nothing() {
        let ctx = InitContext {
            dry_run: true,
            ..Default::default()
        };
        let temp = TempDir::new().unwrap();
        let missing = temp.path().join(WISSETTY_DIR).join(HOOKS_JSON);
        assert!(patch_wissetty_hooks_json(&missing, ctx).unwrap());
        assert!(!temp.path().join(WISSETTY_DIR).exists());

        let content = with_matcher("shell".into()).to_string();
        let (_temp, path) = write(&content);
        assert!(remove_from_wissetty_hooks_json(&path, ctx).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn unusable_files_are_left_unchanged() {
        for content in [
            "{not json",
            "[]",
            r#"{"hooks": []}"#,
            r#"{"hooks": {"PreToolUse": {}}}"#,
        ] {
            let (_temp, path) = write(content);
            assert!(
                patch_wissetty_hooks_json(&path, InitContext::default()).is_err(),
                "{content}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
        }
    }

    #[test]
    fn only_a_matcher_that_covers_shell_counts_as_installed() {
        for matcher in [
            "",
            "*",
            "shell",
            "Shell",
            "Bash",
            "read|shell",
            "read, bash",
        ] {
            assert!(
                wissetty_hook_already_present(&with_matcher(matcher.into())),
                "{matcher:?}"
            );
        }
        assert!(wissetty_hook_already_present(&with_matcher(
            serde_json::Value::Null
        )));
        for matcher in ["read", "shellfish", "sh.*"] {
            assert!(
                !wissetty_hook_already_present(&with_matcher(matcher.into())),
                "{matcher:?}"
            );
        }
    }
}
