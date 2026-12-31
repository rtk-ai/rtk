//! Instruction-only agents: configured by writing an instructions file, no hook installed.

use super::*;
use crate::core::user_dirs;

/// Agents without a command hook must prefix `rtk` themselves, which only the `full` level
/// teaches, so they always receive `RTK_AWARENESS_FULL`. This prints the one-line note that
/// tells the user why their configured `awareness.level` was not applied.
fn print_instructions_agents_awareness_note(agent: &str, ctx: InitContext) {
    let prefix = if ctx.dry_run { "[dry-run] " } else { "  " };
    let ignored = if ctx.awareness == AwarenessLevel::Full {
        String::new()
    } else {
        format!(
            " (config awareness.level = \"{}\" does not apply here)",
            ctx.awareness
        )
    };
    println!(
        "{prefix}Awareness: full — {agent} has no command hook, so the agent is told to prefix rtk itself{ignored}"
    );
}

const CLINE_RULES: &str = ".clinerules";
const WINDSURF_RULES: &str = ".windsurfrules";
const KILOCODE_RULES: &str = ".kilocode/rules/rtk-rules.md";

/// The test the installers below use to tell that a rules file already carries RTK.
fn rules_mention_rtk(content: &str) -> bool {
    content.contains("RTK") || content.contains("rtk")
}

fn project_file_has(name: &str, carries_rtk: impl Fn(&str) -> bool) -> bool {
    fs::read_to_string(user_dirs::in_working_dir(name)).is_ok_and(|content| carries_rtk(&content))
}

/// Returns true if this project's `.clinerules` carries the RTK instructions.
pub fn is_cline_configured() -> bool {
    project_file_has(CLINE_RULES, rules_mention_rtk)
}

/// Returns true if this project's `.windsurfrules` carries the RTK instructions.
pub fn is_windsurf_configured() -> bool {
    project_file_has(WINDSURF_RULES, rules_mention_rtk)
}

/// Returns true if this project has the Kilo Code RTK rules file.
pub fn is_kilocode_configured() -> bool {
    project_file_has(KILOCODE_RULES, rules_mention_rtk)
}

/// Returns true if this project's `AGENTS.md` carries the RTK instructions block.
/// Codex references `@RTK.md` there instead, so the inline block is Kimi's.
pub fn is_kimi_configured() -> bool {
    project_file_has(AGENTS_MD, |content| content.contains(RTK_BLOCK_START))
}

// Cline / Roo Code support

pub(super) fn run_cline_mode(ctx: InitContext) -> Result<()> {
    let _scope = ProjectScope::enter(ctx);
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    // Cline reads .clinerules from the project root (workspace-scoped)
    let rules_path = user_dirs::in_working_dir(CLINE_RULES);

    let existing = fs::read_to_string(&rules_path).unwrap_or_default();
    if existing.contains("RTK") || existing.contains("rtk") {
        if !dry_run {
            println!("\nRTK already configured for Cline in this project.\n");
            println!("  Rules: .clinerules (already present)");
        }
    } else {
        let new_content = if existing.trim().is_empty() {
            RTK_AWARENESS_FULL.to_string()
        } else {
            format!("{}\n\n{}", existing.trim(), RTK_AWARENESS_FULL)
        };
        if dry_run {
            preview(&rules_path, WriteKind::Instructions);
            println!(
                "[dry-run] would write .clinerules: {}",
                rules_path.display()
            );
            if verbose > 0 {
                println!("[dry-run] content:\n{}", new_content);
            }
        } else {
            patch_instructions(&rules_path, &new_content).context("Failed to write .clinerules")?;

            if verbose > 0 {
                eprintln!("Wrote .clinerules");
            }

            println!("\nRTK configured for Cline.\n");
            println!("  Rules: .clinerules (installed)");
        }
    }
    print_instructions_agents_awareness_note("Cline", ctx);
    if !dry_run {
        println!("  Cline will now use rtk commands for token savings.");
        println!("  Test with: git status\n");
    }

    Ok(())
}

pub(super) fn run_windsurf_mode(ctx: InitContext) -> Result<()> {
    let _scope = ProjectScope::enter(ctx);
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    // Windsurf reads .windsurfrules from the project root (workspace-scoped).
    // Global rules (~/.codeium/windsurf/memories/global_rules.md) are unreliable.
    let rules_path = user_dirs::in_working_dir(WINDSURF_RULES);

    let existing = fs::read_to_string(&rules_path).unwrap_or_default();
    if existing.contains("RTK") || existing.contains("rtk") {
        if !dry_run {
            println!("\nRTK already configured for Windsurf in this project.\n");
            println!("  Rules: .windsurfrules (already present)");
        }
    } else {
        let new_content = if existing.trim().is_empty() {
            RTK_AWARENESS_FULL.to_string()
        } else {
            format!("{}\n\n{}", existing.trim(), RTK_AWARENESS_FULL)
        };
        if dry_run {
            preview(&rules_path, WriteKind::Instructions);
            println!(
                "[dry-run] would write .windsurfrules: {}",
                rules_path.display()
            );
            if verbose > 0 {
                println!("[dry-run] content:\n{}", new_content);
            }
        } else {
            patch_instructions(&rules_path, &new_content)
                .context("Failed to write .windsurfrules")?;

            if verbose > 0 {
                eprintln!("Wrote .windsurfrules");
            }

            println!("\nRTK configured for Windsurf Cascade.\n");
            println!("  Rules: .windsurfrules (installed)");
        }
    }
    print_instructions_agents_awareness_note("Windsurf", ctx);
    if !dry_run {
        println!("  Cascade will now use rtk commands for token savings.");
        println!("  Restart Windsurf. Test with: git status\n");
    }

    Ok(())
}

// Kilo Code support

pub fn run_kilocode_mode(ctx: InitContext) -> Result<()> {
    let _scope = ProjectScope::enter(ctx);
    run_kilocode_mode_at(&user_dirs::current_dir()?, ctx)
}

fn run_kilocode_mode_at(base_dir: &Path, ctx: InitContext) -> Result<()> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    // Kilo Code reads .kilocode/rules/ from the project root (workspace-scoped)
    let target_dir = base_dir.join(".kilocode/rules");
    let rules_path = target_dir.join("rtk-rules.md");

    let existing = fs::read_to_string(&rules_path).unwrap_or_default();
    if existing.contains("RTK") || existing.contains("rtk") {
        if !dry_run {
            println!("\nRTK already configured for Kilo Code in this project.\n");
            println!("  Rules: .kilocode/rules/rtk-rules.md (already present)");
        }
    } else {
        let new_content = if existing.trim().is_empty() {
            RTK_AWARENESS_FULL.to_string()
        } else {
            format!("{}\n\n{}", existing.trim(), RTK_AWARENESS_FULL)
        };
        if dry_run {
            preview(&rules_path, WriteKind::Owned);
            println!(
                "[dry-run] would write {}: (and create parent dir if missing)",
                rules_path.display()
            );
            if verbose > 0 {
                println!("[dry-run] content:\n{}", new_content);
            }
        } else {
            atomic_write(&rules_path, &new_content)
                .context("Failed to write .kilocode/rules/rtk-rules.md")?;

            if verbose > 0 {
                eprintln!("Wrote .kilocode/rules/rtk-rules.md");
            }

            println!("\nRTK configured for Kilo Code.\n");
            println!("  Rules: .kilocode/rules/rtk-rules.md (installed)");
        }
    }
    print_instructions_agents_awareness_note("Kilo Code", ctx);
    if dry_run {
        print_dry_run_footer();
    } else {
        println!("  Kilo Code will now use rtk commands for token savings.");
        println!("  Test with: git status\n");
    }

    Ok(())
}

// Kimi AI support
//
// Kimi Code CLI has NO `.kimirules` convention — that file is never read.
// It loads project-level instructions from `AGENTS.md` in the project root
// (docs: kimi.com/help/kimi-code/cli-customization). Its PreToolUse hooks are
// gate-only (allow/deny + feedback string) and cannot rewrite a command, so
// `git status` -> `rtk git status` is impossible via a hook. We therefore
// inject an RTK instructions block into AGENTS.md — same mechanism as Codex.

pub fn run_kimi_mode(ctx: InitContext) -> Result<()> {
    let _scope = ProjectScope::enter(ctx);
    run_kimi_mode_at(&user_dirs::current_dir()?, ctx)
}

fn run_kimi_mode_at(base_dir: &Path, ctx: InitContext) -> Result<()> {
    // Kimi reads AGENTS.md from the project root (workspace-scoped).
    let agents_md_path = base_dir.join(AGENTS_MD);

    write_rtk_block(
        &agents_md_path,
        &rtk_block(RTK_AWARENESS_FULL),
        "RTK instructions",
        "rtk init --agent kimi",
        ctx,
    )?;

    print_instructions_agents_awareness_note("Kimi AI", ctx);
    if !ctx.dry_run {
        println!("\nRTK configured for Kimi AI.\n");
        println!("  AGENTS.md: {}", agents_md_path.display());
        println!("  Kimi AI will now use rtk commands for token savings.");
        println!("  Test with: git status\n");
    }

    Ok(())
}

pub fn uninstall_windsurf(ctx: InitContext) -> Result<()> {
    remove_awareness_file(
        &user_dirs::current_dir()?.join(".windsurfrules"),
        "Windsurf",
        ctx,
    )
}

pub fn uninstall_cline(ctx: InitContext) -> Result<()> {
    remove_awareness_file(&user_dirs::current_dir()?.join(".clinerules"), "Cline", ctx)
}

pub fn uninstall_kilocode(ctx: InitContext) -> Result<()> {
    remove_awareness_file(
        &user_dirs::current_dir()?.join(".kilocode/rules/rtk-rules.md"),
        "Kilo Code",
        ctx,
    )
}

pub fn uninstall_kimi(ctx: InitContext) -> Result<()> {
    uninstall_kimi_at(&user_dirs::current_dir()?, ctx)
}

fn strip_awareness(content: &str) -> Option<String> {
    let at = content.find(RTK_AWARENESS_FULL)?;
    let before = content[..at].trim_end();
    let after = content[at + RTK_AWARENESS_FULL.len()..].trim_start();
    Some(match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{before}\n"),
        (true, false) => after.to_string(),
        (false, false) => format!("{before}\n\n{after}"),
    })
}

fn remove_awareness_file(path: &Path, agent: &str, ctx: InitContext) -> Result<()> {
    let Ok(content) = fs::read_to_string(path) else {
        println!(
            "RTK is not set up for {agent} here: {} not found.",
            path.display()
        );
        return Ok(());
    };
    let Some(rest) = strip_awareness(&content) else {
        if content.contains("RTK") || content.contains("rtk") {
            println!(
                "[warn] {} mentions RTK, but not in the form `rtk init --agent` writes; nothing was removed. Edit it by hand.",
                path.display()
            );
        } else {
            println!(
                "RTK is not set up for {agent} here: {} has no RTK instructions.",
                path.display()
            );
        }
        return Ok(());
    };
    finish_removal(path, &rest, agent, "RTK instructions", ctx)
}

fn uninstall_kimi_at(base_dir: &Path, ctx: InitContext) -> Result<()> {
    let path = base_dir.join(AGENTS_MD);
    let Ok(content) = fs::read_to_string(&path) else {
        println!(
            "RTK is not set up for Kimi AI here: {} not found.",
            path.display()
        );
        return Ok(());
    };
    let (rest, removed) = remove_rtk_block(&content);
    if !removed {
        println!(
            "RTK is not set up for Kimi AI here: {} has no RTK block.",
            path.display()
        );
        return Ok(());
    }
    finish_removal(&path, &rest, "Kimi AI", "RTK block", ctx)
}

fn finish_removal(
    path: &Path,
    rest: &str,
    agent: &str,
    what: &str,
    ctx: InitContext,
) -> Result<()> {
    if ctx.dry_run {
        println!("[dry-run] would remove the {what} from {}", path.display());
        return Ok(());
    }
    let before = fs::read(path).ok();
    atomic_write(path, rest).with_context(|| format!("Failed to write {}", path.display()))?;
    println!("RTK uninstalled ({agent}):");
    if rest.trim().is_empty() {
        println!(
            "  - {}: {what} removed; nothing else was in it, the empty file is kept",
            path.display()
        );
    } else {
        println!("  - {}: {what} removed, the rest kept", path.display());
    }
    for line in super::tracked_change_lines(&[(path.to_path_buf(), before)], ctx) {
        println!("  - {line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::codex::{codex_rtk_md_content, run_codex_mode_with_paths};
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn uninstall_removes_only_what_init_wrote() {
        let temp = TempDir::new().unwrap();
        let rules = temp.path().join(".windsurfrules");
        fs::write(&rules, format!("# mine\n\n{RTK_AWARENESS_FULL}")).unwrap();
        remove_awareness_file(&rules, "Windsurf", InitContext::default()).unwrap();
        assert_eq!(fs::read_to_string(&rules).unwrap(), "# mine\n");

        fs::write(&rules, RTK_AWARENESS_FULL).unwrap();
        remove_awareness_file(&rules, "Windsurf", InitContext::default()).unwrap();
        assert_eq!(fs::read_to_string(&rules).unwrap(), "");

        fs::write(&rules, "use rtk git status, my own words\n").unwrap();
        remove_awareness_file(&rules, "Windsurf", InitContext::default()).unwrap();
        assert_eq!(
            fs::read_to_string(&rules).unwrap(),
            "use rtk git status, my own words\n"
        );
    }

    #[test]
    fn uninstall_dry_run_changes_nothing() {
        let temp = TempDir::new().unwrap();
        let rules = temp.path().join(".clinerules");
        fs::write(&rules, RTK_AWARENESS_FULL).unwrap();
        let dry = InitContext {
            dry_run: true,
            ..Default::default()
        };
        remove_awareness_file(&rules, "Cline", dry).unwrap();
        assert_eq!(fs::read_to_string(&rules).unwrap(), RTK_AWARENESS_FULL);
    }

    #[test]
    fn kilocode_and_kimi_uninstall_reverse_their_init() {
        let temp = TempDir::new().unwrap();
        run_kilocode_mode_at(temp.path(), InitContext::default()).unwrap();
        let rules = temp.path().join(".kilocode/rules/rtk-rules.md");
        remove_awareness_file(&rules, "Kilo Code", InitContext::default()).unwrap();
        assert_eq!(fs::read_to_string(&rules).unwrap(), "");

        let agents = temp.path().join(AGENTS_MD);
        fs::write(&agents, "# Team rules\n").unwrap();
        run_kimi_mode_at(temp.path(), InitContext::default()).unwrap();
        assert!(
            fs::read_to_string(&agents)
                .unwrap()
                .contains(RTK_BLOCK_START)
        );
        uninstall_kimi_at(temp.path(), InitContext::default()).unwrap();
        assert_eq!(fs::read_to_string(&agents).unwrap(), "# Team rules\n");

        fs::write(&agents, "\n\n\n").unwrap();
        run_kimi_mode_at(temp.path(), InitContext::default()).unwrap();
        uninstall_kimi_at(temp.path(), InitContext::default()).unwrap();
        assert!(agents.is_file());
        assert!(
            !fs::read_to_string(&agents)
                .unwrap()
                .contains(RTK_BLOCK_START)
        );
    }

    #[test]
    fn test_kilocode_rules_file_is_rtks_own_and_takes_no_backup() {
        let temp = TempDir::new().unwrap();
        let rules = temp.path().join(".kilocode/rules/rtk-rules.md");
        fs::create_dir_all(rules.parent().unwrap()).unwrap();
        fs::write(&rules, "team notes\n").unwrap();

        run_kilocode_mode_at(temp.path(), InitContext::default()).unwrap();

        assert!(fs::read_to_string(&rules).unwrap().contains("rtk"));
        assert!(
            !temp
                .path()
                .join(".kilocode/rules/rtk-rules.md.bak")
                .exists()
        );
    }

    #[test]
    fn test_kilocode_mode_creates_rules_file() {
        let temp = TempDir::new().unwrap();
        run_kilocode_mode_at(temp.path(), InitContext::default()).unwrap();

        let rules_path = temp.path().join(".kilocode/rules/rtk-rules.md");
        assert!(rules_path.exists(), "Rules file should be created");
        let content = fs::read_to_string(&rules_path).unwrap();
        assert_eq!(content, RTK_AWARENESS_FULL);
    }

    #[test]
    fn test_kilocode_mode_is_idempotent() {
        let temp = TempDir::new().unwrap();
        run_kilocode_mode_at(temp.path(), InitContext::default()).unwrap();

        let path = temp.path().join(".kilocode/rules/rtk-rules.md");
        let first = fs::read_to_string(&path).unwrap();

        // Second run should not overwrite
        run_kilocode_mode_at(temp.path(), InitContext::default()).unwrap();
        let second = fs::read_to_string(&path).unwrap();
        assert_eq!(first, second, "Idempotent: content should not change");
    }

    #[test]
    fn test_kimi_mode_writes_agents_md() {
        let temp = TempDir::new().unwrap();
        run_kimi_mode_at(temp.path(), InitContext::default()).unwrap();

        // Kimi reads AGENTS.md, NOT .kimirules (which it does not support).
        let agents_md = temp.path().join("AGENTS.md");
        assert!(agents_md.exists(), "AGENTS.md should be created");
        assert!(
            !temp.path().join(".kimirules").exists(),
            ".kimirules must not be created (unsupported by kimi-cli)"
        );
        let content = fs::read_to_string(&agents_md).unwrap();
        assert!(
            content.contains(RTK_BLOCK_START),
            "AGENTS.md should contain the RTK instructions block"
        );
    }

    #[test]
    fn test_kimi_mode_is_idempotent() {
        let temp = TempDir::new().unwrap();
        run_kimi_mode_at(temp.path(), InitContext::default()).unwrap();

        let path = temp.path().join("AGENTS.md");
        let first = fs::read_to_string(&path).unwrap();

        // Second run is an upsert no-op.
        run_kimi_mode_at(temp.path(), InitContext::default()).unwrap();
        let second = fs::read_to_string(&path).unwrap();
        assert_eq!(first, second, "Idempotent: content should not change");
    }
    #[test]
    fn test_agents_get_appropriate_awareness_at_every_level() {
        for level in [
            AwarenessLevel::Default,
            AwarenessLevel::High,
            AwarenessLevel::Full,
        ] {
            let ctx = InitContext {
                awareness: level,
                ..Default::default()
            };
            let temp = TempDir::new().unwrap();

            run_kilocode_mode_at(temp.path(), ctx).unwrap();
            assert_eq!(
                fs::read_to_string(temp.path().join(".kilocode/rules/rtk-rules.md")).unwrap(),
                RTK_AWARENESS_FULL,
                "kilocode with level {level}"
            );

            run_kimi_mode_at(temp.path(), ctx).unwrap();
            let agents_md = fs::read_to_string(temp.path().join(AGENTS_MD)).unwrap();
            assert!(
                agents_md.contains(RTK_AWARENESS_FULL),
                "kimi with level {level}"
            );

            let codex_agents = temp.path().join("codex").join(AGENTS_MD);
            let codex_rtk = temp.path().join("codex").join(RTK_MD);
            fs::create_dir_all(temp.path().join("codex")).unwrap();
            run_codex_mode_with_paths(
                codex_agents,
                codex_rtk.clone(),
                temp.path().join("codex/hooks.json"),
                false,
                ctx,
            )
            .unwrap();
            assert_eq!(
                fs::read_to_string(&codex_rtk).unwrap(),
                codex_rtk_md_content(level),
                "codex with level {level}"
            );
        }
    }
}
