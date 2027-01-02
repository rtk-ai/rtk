//! Gemini agent: hook install/uninstall helpers.

use super::*;
use crate::hooks::constants::{
    BEFORE_TOOL_KEY, GEMINI_DIR, GEMINI_HOOK_FILE, HOOKS_SUBDIR, SETTINGS_JSON,
};

const GEMINI_MD: &str = "GEMINI.md";

// Gemini CLI support

/// Gemini hook wrapper script — delegates to `rtk hook gemini`
const GEMINI_HOOK_SCRIPT: &str = r#"#!/bin/bash
exec rtk hook gemini
"#;

fn resolve_gemini_dir() -> Result<PathBuf> {
    resolve_home_subdir(GEMINI_DIR)
}

/// Entry point for `rtk init --gemini`
pub fn run_gemini(
    global: bool,
    hook_only: bool,
    patch_mode: PatchMode,
    ctx: InitContext,
) -> Result<()> {
    let InitContext { dry_run, .. } = ctx;
    if !global {
        anyhow::bail!("Gemini support is global-only. Use: rtk init -g --gemini");
    }

    let gemini_dir = resolve_gemini_dir()?;
    if !dry_run {
        fs::create_dir_all(&gemini_dir).with_context(|| {
            format!(
                "Failed to create Gemini config dir: {}",
                gemini_dir.display()
            )
        })?;
    }

    // 1. Install hook script
    let hook_dir = gemini_dir.join("hooks");
    if !dry_run {
        fs::create_dir_all(&hook_dir)
            .with_context(|| format!("Failed to create hook dir: {}", hook_dir.display()))?;
    }
    let hook_path = hook_dir.join(GEMINI_HOOK_FILE);
    write_if_changed(&hook_path, GEMINI_HOOK_SCRIPT, "Gemini hook", ctx)?;

    #[cfg(unix)]
    if !dry_run {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("Failed to set hook permissions: {}", hook_path.display()))?;
    }

    // Store integrity baseline for tamper detection (skip in dry-run)
    if !dry_run {
        integrity::store_hash(&hook_path).with_context(|| {
            format!("Failed to store integrity hash for {}", hook_path.display())
        })?;
    }

    // 2. Install GEMINI.md (RTK awareness for Gemini)
    if !hook_only {
        let gemini_md_path = gemini_dir.join(GEMINI_MD);
        write_if_changed(
            &gemini_md_path,
            awareness_content(ctx.awareness),
            GEMINI_MD,
            ctx,
        )?;
    }

    // 3. Patch ~/.gemini/settings.json
    let settings_parse_failed = patch_gemini_settings(&gemini_dir, &hook_path, patch_mode, ctx)?;

    if dry_run {
        print_dry_run_footer();
    } else {
        println!("\nGemini CLI hook installed (global).\n");
        println!("  Hook: {}", hook_path.display());
        if !hook_only {
            println!("  GEMINI.md: {}", gemini_dir.join(GEMINI_MD).display());
        }
        if settings_parse_failed {
            println!(
                "  settings.json: NOT patched (existing file could not be parsed; see warning above)"
            );
        }
        println!("  Restart Gemini CLI. Test with: git status\n");
    }
    Ok(())
}

/// Print the manual-setup instructions for ~/.gemini/settings.json, shared by
/// PatchMode::Skip and the unparseable-settings fallback in
/// `patch_gemini_settings`.
fn print_gemini_manual_setup(settings_path: &Path) {
    println!(
        "\nManual setup needed: add RTK hook to {}\n\
         See: https://github.com/rtk-ai/rtk#gemini-cli",
        settings_path.display()
    );
}

fn is_gemini_rtk_hook_command(cmd: &str, hook_cmd: &str) -> bool {
    let trimmed = cmd.trim();
    trimmed == hook_cmd
        || trimmed.contains(GEMINI_HOOK_FILE)
        || trimmed == "rtk hook gemini"
        || trimmed.ends_with("rtk hook gemini")
}

fn gemini_group_covers_shell(group: &serde_json::Value) -> bool {
    match group.get("matcher") {
        None | Some(serde_json::Value::Null) => true,
        Some(matcher) => matcher.as_str().is_some_and(|pattern| {
            pattern.is_empty()
                || pattern == "*"
                || pattern == "run_shell_command"
                || pattern
                    .split(['|', ','])
                    .any(|name| name.trim() == "run_shell_command")
        }),
    }
}

fn gemini_hook_already_present(root: &serde_json::Value, hook_cmd: &str) -> bool {
    hook_present(
        root,
        BEFORE_TOOL_KEY,
        HookEntries::Grouped,
        gemini_group_covers_shell,
        |hook| is_command_hook(hook, |cmd| is_gemini_rtk_hook_command(cmd, hook_cmd)),
    )
}

fn remove_gemini_hook_from_json(root: &mut serde_json::Value, hook_cmd: &str) -> bool {
    remove_hook_entries(root, BEFORE_TOOL_KEY, HookEntries::Grouped, |hook| {
        is_command_hook(hook, |cmd| is_gemini_rtk_hook_command(cmd, hook_cmd))
    })
}

/// Patch ~/.gemini/settings.json with the BeforeTool hook.
///
/// Returns `Ok(true)` when the existing settings.json could not be parsed
/// (so the caller can tell an honest "hook installed, settings.json NOT
/// patched" apart from every other reason nothing changed — already
/// patched, `PatchMode::Skip`, declined at the `Ask` prompt, dry-run).
fn patch_gemini_settings(
    gemini_dir: &Path,
    hook_path: &Path,
    patch_mode: PatchMode,
    ctx: InitContext,
) -> Result<bool> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let settings_path = gemini_dir.join(SETTINGS_JSON);
    let hook_cmd = hook_path.to_string_lossy().to_string();

    // Read or create settings.json
    let mut settings: serde_json::Value = if settings_path.exists() {
        let content = fs::read_to_string(&settings_path)
            .with_context(|| format!("Failed to read {}", settings_path.display()))?;
        let content = strip_leading_bom(&content);

        if content.trim().is_empty() {
            serde_json::json!({})
        } else {
            match from_json_str(content) {
                Ok(v) => v,
                Err(e) => {
                    // A parse failure must not abort the whole `rtk init` run
                    // (run_gemini has already written the hook script,
                    // GEMINI.md, and the integrity baseline by this point).
                    // Treat it like PatchMode::Skip: warn, tell the user how
                    // to patch it themselves, and leave the file untouched.
                    eprintln!(
                        "Warning: failed to parse {} as JSON: {}",
                        settings_path.display(),
                        e
                    );
                    print_gemini_manual_setup(&settings_path);
                    return Ok(true);
                }
            }
        }
    } else {
        serde_json::json!({})
    };

    if gemini_hook_already_present(&settings, &hook_cmd) {
        if verbose > 0 {
            eprintln!("Gemini settings.json already has RTK hook");
        }
        return Ok(false);
    }

    // Ask user before patching
    if patch_mode == PatchMode::Skip {
        print_gemini_manual_setup(&settings_path);
        return Ok(false);
    }

    if patch_mode == PatchMode::Ask {
        if dry_run {
            println!(
                "[dry-run] would prompt before patching {}",
                settings_path.display()
            );
        } else {
            let question = format!("Patch {} with RTK hook?", settings_path.display());
            let accepted = if crate::core::ask::interactive() {
                crate::core::ask::confirm_yes(
                    &question,
                    "add the RTK BeforeTool hook",
                    "add the hook by hand later",
                )?
            } else {
                print!("{question} [y/N] ");
                std::io::Write::flush(&mut std::io::stdout())?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                answer.trim().eq_ignore_ascii_case("y")
            };
            if !accepted {
                println!("Skipped. Add hook manually later.");
                return Ok(false);
            }
        }
    }

    // Build hook entry matching Gemini CLI format
    let hook_entry = serde_json::json!({
        "matcher": "run_shell_command",
        "hooks": [{
            "type": "command",
            "command": hook_cmd
        }]
    });

    // Insert into settings
    let hooks = settings
        .as_object_mut()
        .context("settings.json is not an object")?
        .entry("hooks")
        .or_insert(serde_json::json!({}));

    let before_tool = hooks
        .as_object_mut()
        .context("hooks is not an object")?
        .entry(BEFORE_TOOL_KEY)
        .or_insert(serde_json::json!([]));

    before_tool
        .as_array_mut()
        .context("BeforeTool is not an array")?
        .push(hook_entry);

    let content = serde_json::to_string_pretty(&settings)?;

    if dry_run {
        println!(
            "[dry-run] would patch Gemini settings.json: {}",
            settings_path.display()
        );
        if verbose > 0 {
            println!("[dry-run] content:\n{}", content);
        }
        return Ok(false);
    }

    atomic_write(&settings_path, &content)
        .with_context(|| format!("Failed to write {}", settings_path.display()))?;

    if verbose > 0 {
        eprintln!("Patched {}", settings_path.display());
    }

    Ok(false)
}

/// Remove Gemini artifacts during uninstall
pub(super) fn uninstall_gemini(ctx: InitContext) -> Result<Vec<String>> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let mut removed = Vec::new();
    let gemini_dir = match resolve_gemini_dir() {
        Ok(d) => d,
        Err(_) => return Ok(removed),
    };

    // Remove hook
    let hook_path = gemini_dir.join(HOOKS_SUBDIR).join(GEMINI_HOOK_FILE);
    if hook_path.exists() {
        if dry_run {
            println!(
                "[dry-run] would remove Gemini hook: {}",
                hook_path.display()
            );
        } else {
            // nosemgrep: filesystem-deletion -- expected in hooks/init uninstall-path cleanup and tests.
            fs::remove_file(&hook_path)
                .with_context(|| format!("Failed to remove {}", hook_path.display()))?;
        }
        removed.push(format!("Gemini hook: {}", hook_path.display()));
    }

    // Remove GEMINI.md
    let gemini_md = gemini_dir.join(GEMINI_MD);
    if gemini_md.exists() {
        if dry_run {
            println!("[dry-run] would remove GEMINI.md: {}", gemini_md.display());
        } else {
            // nosemgrep: filesystem-deletion -- expected in hooks/init uninstall-path cleanup and tests.
            fs::remove_file(&gemini_md)
                .with_context(|| format!("Failed to remove {}", gemini_md.display()))?;
        }
        removed.push(format!("GEMINI.md: {}", gemini_md.display()));
    }

    // Remove only RTK's hook entry from settings.json (keep sibling user hooks).
    let settings_path = gemini_dir.join(SETTINGS_JSON);
    let expected_hook_cmd = hook_path.to_string_lossy().to_string();
    if settings_path.exists() {
        let content = fs::read_to_string(&settings_path)?;
        if let Ok(mut settings) = from_json_str::<serde_json::Value>(&content)
            && remove_gemini_hook_from_json(&mut settings, &expected_hook_cmd)
        {
            if dry_run {
                println!(
                    "[dry-run] would remove RTK hook from Gemini settings.json: {}",
                    settings_path.display()
                );
            } else {
                let new_content = serde_json::to_string_pretty(&settings)?;
                fs::write(&settings_path, new_content)?;
            }
            removed.push("Gemini settings.json: removed RTK hook entry".to_string());
        }
    }

    if verbose > 0 && !removed.is_empty() {
        eprintln!("Gemini artifacts removed");
    }

    Ok(removed)
}

/// Returns true if Gemini CLI RTK hook is configured in settings.json.
pub fn is_configured() -> bool {
    let Ok(gemini_dir) = resolve_gemini_dir() else {
        return false;
    };
    let settings_path = gemini_dir.join(SETTINGS_JSON);
    if let Ok(content) = fs::read_to_string(&settings_path)
        && let Ok(settings) = from_json_str::<serde_json::Value>(&content)
    {
        let before_tool_pointer = format!("/hooks/{}", BEFORE_TOOL_KEY);
        if let Some(hooks) = settings.pointer(&before_tool_pointer)
            && let Some(arr) = hooks.as_array()
        {
            return arr.iter().any(|h| {
                let matcher = h.get("matcher").and_then(|m| m.as_str());
                let matches_shell = matcher == Some("run_shell_command") || matcher == Some("*");
                matches_shell
                    && h.pointer("/hooks/0/command")
                        .and_then(|v| v.as_str())
                        .is_some_and(|c| c.contains("rtk"))
            });
        }
    }
    false
}

#[cfg(all(test, feature = "engine"))]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[test]
    fn test_patch_gemini_settings_keeps_file_mode() {
        let tmp = TempDir::new().expect("create temp dir");
        let gemini_dir = tmp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("create .gemini");
        let settings_path = gemini_dir.join(SETTINGS_JSON);
        if !seed_with_mode(&settings_path, b"{\"model\": \"foo\"}", 0o640) {
            return;
        }

        // Under umask 077 a new file would come out 0600.
        test_isolation::with_umask(0o077, || {
            patch_gemini_settings(
                &gemini_dir,
                Path::new("/fake/hook/path"),
                PatchMode::Auto,
                InitContext::default(),
            )
        })
        .expect("patch settings.json");

        let content = fs::read_to_string(&settings_path).expect("read settings.json");
        assert!(content.contains("/fake/hook/path"), "hook must be added");
        assert_eq!(
            mode_of(&settings_path),
            0o640,
            "patch must keep settings.json's mode"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_patch_gemini_settings_writes_through_a_symlink() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().expect("create temp dir");
        let gemini_dir = tmp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).expect("create .gemini");
        let dotfiles = tmp.path().join("dotfiles-settings.json");
        fs::write(&dotfiles, "{\"model\": \"foo\"}").expect("seed the link's target");
        let settings_path = gemini_dir.join(SETTINGS_JSON);
        symlink(&dotfiles, &settings_path).expect("link settings.json");

        patch_gemini_settings(
            &gemini_dir,
            Path::new("/fake/hook/path"),
            PatchMode::Auto,
            InitContext::default(),
        )
        .expect("patch settings.json");

        let link = fs::symlink_metadata(&settings_path).expect("lstat settings.json");
        assert!(link.file_type().is_symlink(), "the link must stay");
        let content = fs::read_to_string(&dotfiles).expect("read the link's target");
        assert!(
            content.contains("/fake/hook/path"),
            "the target gets the hook"
        );
    }

    #[test]
    fn test_gemini_hook_ownership_is_exact_and_preserves_siblings() {
        let hook_cmd = "/home/user/.gemini/hooks/rtk-hook-gemini.sh";
        let mut root = serde_json::json!({
            "hooks": {
                "BeforeTool": [{
                    "matcher": "run_shell_command",
                    "hooks": [
                        {"type": "command", "command": hook_cmd},
                        {"type": "command", "command": "/opt/audit/log-shell.sh"}
                    ]
                }]
            },
            "theme": "dark"
        });
        assert!(gemini_hook_already_present(&root, hook_cmd));
        assert!(remove_gemini_hook_from_json(&mut root, hook_cmd));
        assert!(!remove_gemini_hook_from_json(&mut root, hook_cmd));
        assert_eq!(
            root["hooks"]["BeforeTool"],
            serde_json::json!([
                {"matcher": "run_shell_command", "hooks": [
                    {"type": "command", "command": "/opt/audit/log-shell.sh"}
                ]}
            ])
        );
        assert_eq!(root["theme"], "dark");
    }

    #[test]
    fn test_gemini_hook_presence_ignores_unrelated_rtk_substring_paths() {
        let hook_cmd = "/home/user/.gemini/hooks/rtk-hook-gemini.sh";
        let root = serde_json::json!({"hooks": {"BeforeTool": [
            {"matcher": "run_shell_command", "hooks": [
                {"type": "command", "command": "/opt/smartkit/check.sh"}
            ]}
        ]}});
        assert!(
            !gemini_hook_already_present(&root, hook_cmd),
            "a path that merely contains \"rtk\" must not count as RTK's hook"
        );
        let mut doomed = root.clone();
        assert!(!remove_gemini_hook_from_json(&mut doomed, hook_cmd));
        assert_eq!(doomed, root);
    }

    #[test]
    fn test_patch_gemini_settings_malformed_json_warns_without_overwriting() {
        // A parse failure (not a BOM) must not abort `rtk init` — by the time
        // patch_gemini_settings runs, run_gemini has already written the hook
        // script, GEMINI.md, and the integrity baseline, so aborting here
        // would leave a half-installed state with no summary. Treat it like
        // PatchMode::Skip: warn and continue, and critically still never
        // overwrite the unparsed file. Unlike Skip (and every other
        // non-patch outcome), this path returns Ok(true) so run_gemini's
        // final summary can honestly say settings.json was NOT patched
        // instead of implying full success.
        let tmp = TempDir::new().unwrap();
        let gemini_dir = tmp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir).unwrap();
        let settings_path = gemini_dir.join(SETTINGS_JSON);
        let original = "{\"model\": \"foo\", \"mcpServers\": {},"; // trailing comma
        fs::write(&settings_path, original).unwrap();

        let result = patch_gemini_settings(
            &gemini_dir,
            Path::new("/fake/hook/path"),
            PatchMode::Auto,
            InitContext::default(),
        );

        assert!(
            result.unwrap(),
            "parse failure must be signaled so the summary can say settings.json was NOT patched"
        );

        let content = fs::read_to_string(&settings_path).unwrap();
        assert_eq!(
            content, original,
            "settings.json must not be overwritten when parsing fails"
        );
    }
}
