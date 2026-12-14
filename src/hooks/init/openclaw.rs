//! OpenClaw plugin: install/uninstall helpers.
use super::*;
use crate::hooks::constants::{
    OPENCLAW_DIR, OPENCLAW_EXTENSIONS_SUBDIR, OPENCLAW_PLUGIN_DIR, OPENCLAW_PLUGIN_ENTRY_FILE,
    OPENCLAW_PLUGIN_MANIFEST_FILE,
};

// Embedded OpenClaw plugin (auto-rewrite)
const OPENCLAW_ENTRY: &str = include_str!("../../../openclaw/index.ts");
const OPENCLAW_MANIFEST: &str = include_str!("../../../openclaw/openclaw.plugin.json");

/// `~/.openclaw/extensions/rtk-rewrite`, the directory OpenClaw loads the
/// plugin from, named after the id in its manifest.
pub(super) fn resolve_openclaw_plugin_dir() -> Result<PathBuf> {
    resolve_home_subdir(OPENCLAW_DIR)
        .map(|p| p.join(OPENCLAW_EXTENSIONS_SUBDIR).join(OPENCLAW_PLUGIN_DIR))
}

/// Write the OpenClaw plugin files if missing or outdated.
///
/// Both files are written together: the manifest is what OpenClaw discovers
/// and the entry is what it starts, so leaving either behind is an extension
/// OpenClaw cannot load.
pub(super) fn ensure_openclaw_plugin_installed(plugin_dir: &Path, ctx: InitContext) -> Result<()> {
    write_if_changed(
        &plugin_dir.join(OPENCLAW_PLUGIN_MANIFEST_FILE),
        OPENCLAW_MANIFEST,
        "OpenClaw plugin manifest",
        ctx,
    )?;
    write_if_changed(
        &plugin_dir.join(OPENCLAW_PLUGIN_ENTRY_FILE),
        OPENCLAW_ENTRY,
        "OpenClaw plugin",
        ctx,
    )?;
    Ok(())
}

/// Remove the OpenClaw plugin files from `plugin_dir`.
///
/// The `rtk-rewrite` directory itself goes only when this cleanup emptied it,
/// so anything the user or OpenClaw put there survives.
pub(super) fn remove_openclaw_plugin_from(
    plugin_dir: &Path,
    ctx: InitContext,
) -> Result<Vec<PathBuf>> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let mut removed = Vec::new();

    for name in [OPENCLAW_PLUGIN_MANIFEST_FILE, OPENCLAW_PLUGIN_ENTRY_FILE] {
        let path = plugin_dir.join(name);
        if !path.exists() {
            continue;
        }
        if dry_run {
            println!(
                "[dry-run] would remove OpenClaw plugin file: {}",
                path.display()
            );
        } else {
            // nosemgrep: filesystem-deletion -- expected in hooks/init uninstall-path cleanup and tests.
            fs::remove_file(&path).with_context(|| {
                format!("Failed to remove OpenClaw plugin file: {}", path.display())
            })?;
            if verbose > 0 {
                eprintln!("Removed OpenClaw plugin file: {}", path.display());
            }
        }
        removed.push(path);
    }

    // An `rtk-rewrite` holding nothing but RTK's two files is ours to take
    // back, directory included; anything else in it keeps the directory. In a
    // dry run the two files are still on disk, so this is deliberately
    // counterfactual: it previews the directory removal a real run would do.
    let dir_is_ours_to_remove = removed.len() == 2
        && plugin_dir.read_dir().is_ok_and(|entries| {
            entries.filter_map(std::result::Result::ok).all(|entry| {
                entry.file_name() == OPENCLAW_PLUGIN_MANIFEST_FILE
                    || entry.file_name() == OPENCLAW_PLUGIN_ENTRY_FILE
            })
        });
    if dir_is_ours_to_remove {
        if dry_run {
            println!(
                "[dry-run] would remove OpenClaw plugin directory: {}",
                plugin_dir.display()
            );
        } else {
            // nosemgrep: filesystem-deletion -- expected in hooks/init uninstall-path cleanup and tests.
            fs::remove_dir(plugin_dir).with_context(|| {
                format!(
                    "Failed to remove OpenClaw plugin directory: {}",
                    plugin_dir.display()
                )
            })?;
        }
        removed.push(plugin_dir.to_path_buf());
    }

    Ok(removed)
}

/// Remove the OpenClaw plugin.
pub(super) fn remove_openclaw_plugin(ctx: InitContext) -> Result<Vec<PathBuf>> {
    remove_openclaw_plugin_from(&resolve_openclaw_plugin_dir()?, ctx)
}

/// Install the OpenClaw plugin independently of every other agent's install.
pub(super) fn run_openclaw_only_mode(ctx: InitContext) -> Result<()> {
    let InitContext { dry_run, .. } = ctx;
    let plugin_dir = resolve_openclaw_plugin_dir()?;
    ensure_openclaw_plugin_installed(&plugin_dir, ctx)?;
    if !dry_run {
        println!("\nOpenClaw plugin installed (global).\n");
        println!("  OpenClaw: {}", plugin_dir.display());
        println!("  Restart OpenClaw. Test with: git status\n");
    }
    Ok(())
}

/// Returns true if the OpenClaw RTK plugin is installed.
pub fn is_configured() -> bool {
    resolve_openclaw_plugin_dir().is_ok_and(|plugin_dir| is_configured_in(&plugin_dir))
}

/// [`is_configured`] against an explicit directory.
fn is_configured_in(plugin_dir: &Path) -> bool {
    plugin_dir.join(OPENCLAW_PLUGIN_MANIFEST_FILE).is_file()
        && plugin_dir.join(OPENCLAW_PLUGIN_ENTRY_FILE).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // OpenClaw discovers the extension through the manifest and starts the
    // entry it points at, so the embedded pair has to stay a working pair.
    #[test]
    fn embedded_plugin_files_declare_the_rtk_rewrite_id() {
        assert!(OPENCLAW_MANIFEST.contains("\"id\": \"rtk-rewrite\""));
        assert_eq!(OPENCLAW_PLUGIN_DIR, "rtk-rewrite");
        assert!(OPENCLAW_ENTRY.contains("before_tool_call"));
    }

    #[test]
    fn install_writes_both_files_and_updates_them() {
        let temp = TempDir::new().unwrap();
        let plugin_dir = temp.path().join("rtk-rewrite");

        ensure_openclaw_plugin_installed(&plugin_dir, InitContext::default()).unwrap();
        assert_eq!(
            fs::read_to_string(plugin_dir.join(OPENCLAW_PLUGIN_MANIFEST_FILE)).unwrap(),
            OPENCLAW_MANIFEST
        );
        assert_eq!(
            fs::read_to_string(plugin_dir.join(OPENCLAW_PLUGIN_ENTRY_FILE)).unwrap(),
            OPENCLAW_ENTRY
        );

        fs::write(plugin_dir.join(OPENCLAW_PLUGIN_ENTRY_FILE), "// old").unwrap();
        ensure_openclaw_plugin_installed(&plugin_dir, InitContext::default()).unwrap();
        assert_eq!(
            fs::read_to_string(plugin_dir.join(OPENCLAW_PLUGIN_ENTRY_FILE)).unwrap(),
            OPENCLAW_ENTRY
        );
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let temp = TempDir::new().unwrap();
        let plugin_dir = temp.path().join("rtk-rewrite");
        let ctx = InitContext {
            dry_run: true,
            ..InitContext::default()
        };

        ensure_openclaw_plugin_installed(&plugin_dir, ctx).unwrap();
        assert!(!plugin_dir.join(OPENCLAW_PLUGIN_MANIFEST_FILE).exists());
        assert!(!plugin_dir.join(OPENCLAW_PLUGIN_ENTRY_FILE).exists());
    }

    #[test]
    fn remove_takes_the_directory_back_only_when_it_emptied_it() {
        let temp = TempDir::new().unwrap();

        // Only RTK's two files: the directory goes with them.
        let plugin_dir = temp.path().join("rtk-rewrite");
        ensure_openclaw_plugin_installed(&plugin_dir, InitContext::default()).unwrap();
        let removed = remove_openclaw_plugin_from(&plugin_dir, InitContext::default()).unwrap();
        assert_eq!(removed.len(), 3);
        assert!(!plugin_dir.exists());

        // A user file keeps the directory: only RTK's files are removed.
        ensure_openclaw_plugin_installed(&plugin_dir, InitContext::default()).unwrap();
        fs::write(plugin_dir.join("user-file.txt"), "not ours").unwrap();
        let removed = remove_openclaw_plugin_from(&plugin_dir, InitContext::default()).unwrap();
        assert_eq!(removed.len(), 2);
        assert!(plugin_dir.join("user-file.txt").exists());
        assert!(plugin_dir.is_dir());
    }

    #[test]
    fn remove_reports_a_dry_run_without_touching_anything() {
        let temp = TempDir::new().unwrap();
        let plugin_dir = temp.path().join("rtk-rewrite");
        ensure_openclaw_plugin_installed(&plugin_dir, InitContext::default()).unwrap();
        let ctx = InitContext {
            dry_run: true,
            ..InitContext::default()
        };

        let removed = remove_openclaw_plugin_from(&plugin_dir, ctx).unwrap();
        assert_eq!(removed.len(), 3);
        assert!(plugin_dir.join(OPENCLAW_PLUGIN_MANIFEST_FILE).is_file());
        assert!(plugin_dir.join(OPENCLAW_PLUGIN_ENTRY_FILE).is_file());
    }

    #[test]
    fn is_configured_requires_both_files() {
        let temp = TempDir::new().unwrap();
        let plugin_dir = temp.path().join("rtk-rewrite");

        assert!(!is_configured_in(&plugin_dir));
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join(OPENCLAW_PLUGIN_MANIFEST_FILE),
            OPENCLAW_MANIFEST,
        )
        .unwrap();
        assert!(!is_configured_in(&plugin_dir));
        fs::write(plugin_dir.join(OPENCLAW_PLUGIN_ENTRY_FILE), OPENCLAW_ENTRY).unwrap();
        assert!(is_configured_in(&plugin_dir));
    }
}
