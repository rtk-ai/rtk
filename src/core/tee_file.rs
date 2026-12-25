//! Legacy file-based recovery ("tee" mode) — may be deprecated. Prefer the
//! sqlite recall store (`[retriever] mode = "sqlite"`); see retriever.rs.

use super::tee::RECOVERY_OUTPUT_NOTICE;
use crate::core::config::Config;
use crate::core::retriever::RetrieverConfig;
use crate::core::user_dirs;
use crate::core::user_env;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Sanitize a command slug for use in filenames.
/// Replaces non-alphanumeric chars (except underscore/hyphen) with underscore.
/// Long slugs (usually an embedded file path that duplicates the command the LLM
/// already issued) collapse to a short readable prefix plus a short disambiguating
/// hash, keeping recovery filenames unique but compact — fewer tokens per tee hint.
pub(crate) fn sanitize_slug(slug: &str) -> String {
    let sanitized: String = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    const MAX_READABLE: usize = 24;
    if sanitized.len() <= MAX_READABLE {
        return sanitized;
    }
    let prefix: String = sanitized.chars().take(8).collect();
    format!("{}_{}", prefix, short_hash(&sanitized))
}

/// First 6 hex chars (24 bits) of the SHA-256 of `s` — a compact tag to keep
/// shortened slugs distinct. Not collision-resistant on its own: 24 bits hits a
/// birthday collision after only a few thousand distinct slugs. It's safe here
/// because a clash also requires the identical readable prefix *and* the same
/// epoch second, which together scope tee writes exactly as before.
fn short_hash(s: &str) -> String {
    use base16ct::HexDisplay;
    use sha2::{Digest, Sha256};
    format!("{:x}", HexDisplay(&Sha256::digest(s.as_bytes())[..3]))
}

const LEGACY_ACTIVITY_WINDOW_SECS: u64 = 30 * 86_400;

fn has_recent_logs(dir: &Path, now: SystemTime) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "log"))
        .filter_map(|e| e.metadata().ok())
        .filter_map(|m| m.modified().ok())
        .any(|mtime| {
            now.duration_since(mtime)
                .map(|age| age.as_secs() < LEGACY_ACTIVITY_WINDOW_SECS)
                .unwrap_or(false)
        })
}

pub fn legacy_tee_migration_pending() -> bool {
    let Ok(config) = Config::load() else {
        return false;
    };
    if config.retriever.mode != crate::core::retriever::RecoveryMode::Sqlite {
        return false;
    }
    let Some(dir) = get_tee_dir(&config.retriever) else {
        return false;
    };
    has_recent_logs(&dir, SystemTime::now())
}

pub const LEGACY_TEE_NOTICE: &str = "Recovery hints moved to a sqlite store: read them with `rtk recall <hash>`.\nRecent tee .log files were found; to keep the legacy file mode, run\n`rtk config recall tee`.";

pub const LEGACY_TEE_CONFIG_NOTICE: &str = "Legacy [tee] config detected — file mode kept. A sqlite recall store is now\navailable: run `rtk config recall sqlite` to adopt it (hints become\n`rtk recall <hash>`, see `rtk gain --recalls`).";

pub fn legacy_tee_config_in_use() -> bool {
    Config::load()
        .map(|c| c.migrated_from_legacy_tee)
        .unwrap_or(false)
}

pub const LEGACY_TEE_MERGED_NOTICE: &str = "Legacy [tee] values are still applied alongside your [retriever] section.\nMove them to [retriever] (tee_max_files, tee_max_file_size, tee_directory)\nand remove the [tee] section.";

pub fn legacy_tee_fields_merged_in_use() -> bool {
    Config::load()
        .map(|c| c.legacy_tee_fields_merged)
        .unwrap_or(false)
}

pub(crate) fn resolved_tee_dir() -> Option<PathBuf> {
    let cfg = Config::load().ok()?.retriever;
    get_tee_dir(&cfg)
}

/// In a test build `RTK_TEE_DIR` is only what the test itself set, never an
/// exported one — that names the developer's own spool — and `tee_directory`
/// comes from the test's own configuration. `cleanup_old_files` deletes from
/// whatever this returns, so a test that sets either points it at a directory
/// of its own.
pub(crate) fn get_tee_dir(cfg: &RetrieverConfig) -> Option<PathBuf> {
    if let Some(dir) = user_env::var("RTK_TEE_DIR") {
        return Some(PathBuf::from(dir));
    }
    if let Some(ref dir) = cfg.tee_directory {
        return Some(dir.clone());
    }
    super::user_dirs::data().map(|d| d.join("tee"))
}

/// Remove RTK-owned recovery logs, preserving unrelated files and directories.
pub(crate) fn forget(cfg: &RetrieverConfig) -> anyhow::Result<()> {
    let Some(dir) = get_tee_dir(cfg) else {
        return Ok(());
    };
    // A trailing separator or `.` must not make symlink_metadata follow the
    // configured root before the refusal check.
    let dir: PathBuf = dir.components().collect();
    match std::fs::symlink_metadata(&dir) {
        Ok(metadata) => anyhow::ensure!(
            !metadata.file_type().is_symlink(),
            "Refusing to follow tee spool symlink: {}",
            dir.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => anyhow::bail!("Inspect {}: {e}", dir.display()),
    }
    let mut errors = Vec::new();
    if let Err(e) = forget_directory(&dir, false) {
        errors.push(format!("{e:#}"));
    }
    // Also clean full-edition logs after switching to an OSS binary. Never
    // recurse into arbitrary directories or follow a posthook symlink.
    let posthook = dir.join(super::tee::POSTHOOK_SUBDIR);
    let result = match std::fs::symlink_metadata(&posthook) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(anyhow::anyhow!(
            "Refusing to follow posthook spool symlink: {}",
            posthook.display()
        )),
        Ok(metadata) if metadata.is_dir() => forget_directory(&posthook, true),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow::anyhow!("Inspect {}: {e}", posthook.display())),
    };
    if let Err(e) = result {
        errors.push(format!("{e:#}"));
    }
    anyhow::ensure!(errors.is_empty(), "{}", errors.join("; "));
    Ok(())
}

fn forget_directory(dir: &Path, posthook: bool) -> anyhow::Result<()> {
    use anyhow::Context;

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("Read tee spool {}", dir.display())),
    };
    let mut errors = Vec::new();
    for entry in entries {
        if let Err(e) = entry
            .map_err(anyhow::Error::from)
            .and_then(|entry| forget_entry(entry, posthook))
        {
            errors.push(format!("{e:#}"));
        }
    }
    anyhow::ensure!(errors.is_empty(), "{}", errors.join("; "));
    Ok(())
}

fn is_posthook_slug(slug: &str) -> bool {
    let Some((identity, _)) = slug.split_once('_') else {
        return false;
    };
    let Some((pid, sequence)) = identity.split_once('-') else {
        return false;
    };
    pid.parse::<u32>().is_ok()
        && sequence.parse::<u64>().is_ok()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && sequence.bytes().all(|b| b.is_ascii_digit())
}

fn forget_entry(entry: std::fs::DirEntry, posthook: bool) -> anyhow::Result<()> {
    use anyhow::Context;

    let name = entry.file_name();
    let Some((epoch, slug)) = name
        .to_str()
        .and_then(|s| s.strip_suffix(".log"))
        .and_then(|s| s.split_once('_'))
    else {
        return Ok(());
    };
    // Match write_tee_file, including old unshortened slugs. A custom tee
    // directory can hold unrelated .log files, so extension alone is unsafe.
    if epoch.parse::<u64>().is_err()
        || (posthook && !is_posthook_slug(slug))
        || !epoch.bytes().all(|b| b.is_ascii_digit())
        || !slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Ok(());
    }
    let path = entry.path();
    let kind = entry
        .file_type()
        .with_context(|| format!("Inspect {}", path.display()))?;
    anyhow::ensure!(
        !kind.is_symlink(),
        "Refusing to follow tee log symlink: {}",
        path.display()
    );
    if kind.is_file() {
        // nosemgrep: filesystem-deletion
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("Delete {}", path.display())),
        }
    }
    Ok(())
}

fn cleanup_old_files(dir: &Path, max_files: usize) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "log"))
        .collect();
    if entries.len() <= max_files {
        return;
    }
    entries.sort_by_key(|e| e.file_name());
    let to_remove = entries.len() - max_files;
    for entry in entries.iter().take(to_remove) {
        // nosemgrep: filesystem-deletion
        let _ = std::fs::remove_file(entry.path());
    }
}

fn create_tee_dir(tee_dir: &Path) -> Option<()> {
    if let Some(parent) = tee_dir.parent() {
        let _ = crate::core::utils::create_private_dir(parent);
    }
    crate::core::utils::create_private_dir(tee_dir).ok()
}

fn write_tee_file(
    raw: &str,
    slug: &str,
    dir: &Path,
    max_file_size: usize,
    max_files: usize,
) -> Option<PathBuf> {
    let slug = sanitize_slug(slug);
    let epoch = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let filename = format!("{}_{}.log", epoch, slug);
    write_named_tee_file(raw, &filename, dir, max_file_size, max_files)
}

pub(crate) fn write_named_tee_file(
    raw: &str,
    filename: &str,
    dir: &Path,
    max_file_size: usize,
    max_files: usize,
) -> Option<PathBuf> {
    create_tee_dir(dir)?;
    let filepath = dir.join(filename);
    let content = if raw.len() > max_file_size {
        let boundary = raw
            .char_indices()
            .take_while(|(i, _)| *i < max_file_size)
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        format!(
            "{}\n\n--- truncated at {} bytes ---",
            &raw[..boundary],
            max_file_size
        )
    } else {
        raw.to_string()
    };
    let mut file = crate::core::utils::open_private(
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true),
        &filepath,
    )
    .ok()?;
    use std::io::Write;
    file.write_all(content.as_bytes()).ok()?;
    cleanup_old_files(dir, max_files);
    Some(filepath)
}

/// Convert an MSYS/Git-Bash-style home path (e.g. `/c/Users/name`) to a
/// native Windows path (`C:\Users\name`) so it can be compared against
/// native paths via `strip_prefix`. Git Bash sets `HOME` in this POSIX-like
/// form by default; passed through unconverted, it would never match a
/// native path and would silently defeat the `~/` shorthand entirely.
/// Returns `None` for anything that isn't in this exact shape (already-native
/// paths, e.g. a corporate `HOME` override, are left to the caller as-is).
#[cfg(windows)]
fn msys_home_to_native(raw: &str) -> Option<PathBuf> {
    let rest = raw.strip_prefix('/')?;
    let mut chars = rest.chars();
    let drive = chars.next()?;
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    match chars.next() {
        None => Some(PathBuf::from(format!("{}:\\", drive.to_ascii_uppercase()))),
        Some('/') => {
            let tail: String = chars.collect();
            Some(PathBuf::from(format!(
                "{}:\\{}",
                drive.to_ascii_uppercase(),
                tail.replace('/', "\\")
            )))
        }
        _ => None,
    }
}

/// The home the hint's `~/` and `$HOME/` are expanded against: the invoking
/// shell's `$HOME`, which Git Bash/MSYS set themselves and which can differ
/// from the OS profile folder on redirected/roaming Windows profiles. Falls
/// back to `user_dirs::home` when `HOME` is unset.
fn hint_home() -> Option<PathBuf> {
    // An empty (but set) HOME would otherwise become an empty PathBuf, and
    // `Path::strip_prefix("")` trivially succeeds for any path — every teed
    // file would then read as "home-relative" and get a bogus `~/` prefix.
    let raw = user_dirs::env_path("HOME")
        .and_then(|s| s.into_string().ok())
        .filter(|s| !s.is_empty());
    let from_env = raw.map(|raw| {
        #[cfg(windows)]
        {
            msys_home_to_native(&raw).unwrap_or_else(|| PathBuf::from(raw))
        }
        #[cfg(not(windows))]
        {
            PathBuf::from(raw)
        }
    });
    from_env.or_else(user_dirs::home)
}

fn display_path(path: &Path) -> String {
    if let Some(home) = hint_home()
        && let Ok(relative) = path.strip_prefix(&home)
    {
        // Normalize to forward slashes so the hint never mixes `~/` with
        // native (backslash) separators on Windows.
        let relative = relative
            .display()
            .to_string()
            .replace(std::path::MAIN_SEPARATOR, "/");
        return format!("~/{}", relative);
    }
    path.display().to_string()
}

fn needs_shell_quoting(path: &str) -> bool {
    path.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '\'' | '"'
                    | '\\'
                    | '$'
                    | '`'
                    | '!'
                    | '#'
                    | '&'
                    | '('
                    | ')'
                    | ';'
                    | '<'
                    | '>'
                    | '?'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '|'
                    | '*'
            )
    })
}

fn escape_double_quoted_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | '"' | '$' | '`') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

fn display_shell_path(path: &Path) -> String {
    let display = display_path(path);
    if !needs_shell_quoting(&display) {
        return display;
    }

    if let Some(relative) = display.strip_prefix("~/") {
        let relative = relative.replace(std::path::MAIN_SEPARATOR, "/");
        return format!("\"$HOME/{}\"", escape_double_quoted_path(&relative));
    }

    format!("\"{}\"", escape_double_quoted_path(&display))
}

fn write(cfg: &RetrieverConfig, content: &str, slug: &str) -> Option<PathBuf> {
    let dir = get_tee_dir(cfg)?;
    write_tee_file(
        content,
        slug,
        &dir,
        cfg.tee_max_file_size,
        cfg.tee_max_files,
    )
}

pub(crate) fn format_hint(path: &Path) -> String {
    format!(
        "[full output: {}]{RECOVERY_OUTPUT_NOTICE}",
        display_shell_path(path)
    )
}

pub fn tee_and_hint(cfg: &RetrieverConfig, raw: &str, slug: &str) -> Option<String> {
    let path = write(cfg, raw, slug)?;
    Some(format_hint(&path))
}

pub fn force_tee_hint(cfg: &RetrieverConfig, content: &str, slug: &str) -> Option<String> {
    let path = write(cfg, content, slug)?;
    Some(format!(
        "[full output: {}]{RECOVERY_OUTPUT_NOTICE}",
        display_shell_path(&path)
    ))
}

pub fn force_tee_tail_hint(
    cfg: &RetrieverConfig,
    content: &str,
    slug: &str,
    line_offset: usize,
) -> Option<String> {
    let path = write(cfg, content, slug)?;
    Some(format!(
        "[see remaining: tail -n +{} {}]{RECOVERY_OUTPUT_NOTICE}",
        line_offset,
        display_shell_path(&path)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const MAX_FILE_SIZE: usize = 1_048_576;

    #[test]
    fn test_forget_only_removes_top_level_tee_files() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            tee_directory: Some(dir.path().to_path_buf()),
            ..RetrieverConfig::default()
        };
        let written = write(&cfg, "private output", "cargo test").unwrap();
        // Old versions accepted arbitrarily long sanitized slugs.
        let legacy = dir
            .path()
            .join(format!("1700000000_{}.log", "x".repeat(100)));
        std::fs::write(&legacy, "legacy output").unwrap();
        for name in [
            "notes.log",
            "1234_report final.log",
            "_cmd.log",
            "12_cmd.txt",
            "-123_cmd.log",
            "18446744073709551616_cmd.log",
        ] {
            std::fs::write(dir.path().join(name), "keep").unwrap();
        }
        let nested = dir.path().join("1234_directory.log");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("1234_cmd.log"), "keep").unwrap();
        forget(&cfg).unwrap();
        assert!(!written.exists());
        assert!(!legacy.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 7);
        assert!(nested.join("1234_cmd.log").exists());
        forget(&cfg).unwrap();
    }

    #[test]
    fn test_forget_posthook_scope_and_disabled_capture() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            mode: super::super::retriever::RecoveryMode::Disabled,
            tee_directory: Some(dir.path().to_path_buf()),
            ..RetrieverConfig::default()
        };
        let posthook = dir.path().join(super::super::tee::POSTHOOK_SUBDIR);
        std::fs::create_dir(&posthook).unwrap();
        let owned = posthook.join("1791928800123_1234-0_read_data_json.log");
        std::fs::write(&owned, "private posthook output").unwrap();
        for name in [
            "notes.log",
            "1791928800123_read_data_json.log",
            "1791928800123_abc-0_read_data_json.log",
            "1791928800123_1234-abc_read_data_json.log",
            "1791928800123_1234-0_read data.log",
        ] {
            std::fs::write(posthook.join(name), "keep").unwrap();
        }
        let nested = posthook.join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join(owned.file_name().unwrap()), "keep").unwrap();
        forget(&cfg).unwrap();
        assert!(!owned.exists());
        assert_eq!(std::fs::read_dir(&posthook).unwrap().count(), 6);
        assert!(nested.join(owned.file_name().unwrap()).exists());
        forget(&cfg).unwrap();
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_forget_removes_logs_from_the_posthook_writer() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::core::config::Config::default();
        config.retriever.mode = super::super::retriever::RecoveryMode::Tee;
        config.retriever.tee_directory = Some(dir.path().to_path_buf());
        assert!(
            super::super::tee::posthook_tee_hint(
                &config,
                &"private output\n".repeat(50),
                "read data.json"
            )
            .is_some()
        );
        let posthook = dir.path().join(super::super::tee::POSTHOOK_SUBDIR);
        assert_eq!(std::fs::read_dir(&posthook).unwrap().count(), 1);
        forget(&config.retriever).unwrap();
        assert_eq!(std::fs::read_dir(&posthook).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_forget_rejects_symlinked_tee_root() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("unrelated");
        std::fs::create_dir(&target).unwrap();
        let legacy = target.join("1791928800_cargo_test.log");
        std::fs::write(&legacy, "keep legacy-shaped data").unwrap();
        let posthook = target.join(super::super::tee::POSTHOOK_SUBDIR);
        std::fs::create_dir(&posthook).unwrap();
        let log = posthook.join("1791928800123_1234-0_read_data_json.log");
        std::fs::write(&log, "keep posthook-shaped data").unwrap();
        let link = dir.path().join("linked-tee");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for path in [link.clone(), link.join(""), link.join(".")] {
            let cfg = RetrieverConfig {
                tee_directory: Some(path),
                ..RetrieverConfig::default()
            };
            assert!(forget(&cfg).is_err());
            assert!(legacy.exists());
            assert!(log.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_forget_rejects_posthook_directory_and_file_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            tee_directory: Some(dir.path().join("tee")),
            ..RetrieverConfig::default()
        };
        std::fs::create_dir(cfg.tee_directory.as_ref().unwrap()).unwrap();
        let outside = dir.path().join("unrelated");
        std::fs::create_dir(&outside).unwrap();
        let name = "1791928800123_1234-0_read_data_json.log";
        let target = outside.join(name);
        std::fs::write(&target, "keep").unwrap();
        let posthook = cfg
            .tee_directory
            .as_ref()
            .unwrap()
            .join(super::super::tee::POSTHOOK_SUBDIR);
        std::os::unix::fs::symlink(&outside, &posthook).unwrap();
        let legacy = write(&cfg, "private legacy output", "cargo test").unwrap();
        assert!(forget(&cfg).is_err());
        assert!(!legacy.exists(), "other cleanup still proceeds");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        std::fs::remove_file(&posthook).unwrap();
        std::fs::create_dir(&posthook).unwrap();
        std::os::unix::fs::symlink(&target, posthook.join(name)).unwrap();
        assert!(forget(&cfg).is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "keep");
    }

    #[test]
    fn test_forget_missing_spool_does_not_create_it() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            tee_directory: Some(dir.path().join("missing")),
            ..RetrieverConfig::default()
        };
        forget(&cfg).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn test_forget_honors_tee_environment_override() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            tee_directory: Some(dir.path().join("configured")),
            ..RetrieverConfig::default()
        };
        let configured = write(&cfg, "keep", "cmd").unwrap();
        let overridden = dir.path().join("overridden");
        user_env::with_path("RTK_TEE_DIR", Some(&overridden), || {
            let written = write(&cfg, "forget", "cmd").unwrap();
            forget(&cfg).unwrap();
            assert!(!written.exists());
        });
        assert!(configured.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_forget_does_not_follow_log_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            tee_directory: Some(dir.path().to_path_buf()),
            ..RetrieverConfig::default()
        };
        let target = dir.path().join("unrelated");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("1234_cmd.log")).unwrap();
        assert!(forget(&cfg).is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "keep");
    }

    #[test]
    fn test_sanitize_slug() {
        assert_eq!(sanitize_slug("cargo_test"), "cargo_test");
        assert_eq!(sanitize_slug("cargo test"), "cargo_test");
        assert_eq!(sanitize_slug("cargo-test"), "cargo-test");
        assert_eq!(sanitize_slug("go/test/./pkg"), "go_test___pkg");
        let long = format!("grep_0_{}", "a".repeat(50));
        let short = sanitize_slug(&long);
        assert!(short.len() < 24, "long slug should shorten, got '{short}'");
        assert!(
            short.starts_with("grep_0_a"),
            "keeps a readable prefix, got '{short}'"
        );
        assert_eq!(sanitize_slug(&long), short);
        let other = sanitize_slug(&format!("grep_1_{}", "a".repeat(50)));
        assert_ne!(other, short, "distinct slugs must not collide");
    }

    #[test]
    fn test_write_tee_file_creates_file() {
        let tmpdir = tempfile::tempdir().unwrap();
        let content = "error: test failed\n".repeat(50);
        let result = write_tee_file(&content, "cargo_test", tmpdir.path(), MAX_FILE_SIZE, 20);
        let path = result.expect("tee file written");
        assert!(path.exists());
        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("error: test failed"));
    }

    #[test]
    #[cfg(unix)]
    fn test_write_tee_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let tmpdir = tempfile::tempdir().unwrap();
        let tee_dir = tmpdir.path().join("tee");
        let path = write_tee_file("secret output\n", "grep", &tee_dir, MAX_FILE_SIZE, 20)
            .expect("tee file written");

        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600, "tee file must be owner-only");
        assert_eq!(mode(&tee_dir), 0o700, "tee dir must be owner-only");
    }

    #[test]
    #[cfg(unix)]
    fn test_write_tee_file_owner_only_under_permissive_umask() {
        use std::os::unix::fs::PermissionsExt;

        let tmpdir = tempfile::tempdir().unwrap();
        let tee_dir = tmpdir.path().join("tee");
        let written = crate::core::test_isolation::with_umask(0o000, || {
            write_tee_file("secret\n", "grep", &tee_dir, MAX_FILE_SIZE, 20)
        });

        let path = written.expect("tee file written");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "umask 000 must not widen the tee file");
    }

    #[test]
    fn test_write_tee_file_truncation() {
        let tmpdir = tempfile::tempdir().unwrap();
        let big_output = "x".repeat(2000);
        let result = write_tee_file(&big_output, "test", tmpdir.path(), 1000, 20);
        let path = result.expect("tee file written");
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("--- truncated at 1000 bytes ---"));
        assert!(content.len() < 2000);
    }

    #[test]
    fn test_write_tee_file_truncation_utf8_boundary() {
        let tmpdir = tempfile::tempdir().unwrap();
        let japanese = "\u{6F22}".repeat(333);
        assert_eq!(japanese.len(), 999);
        let result = write_tee_file(&japanese, "test_utf8", tmpdir.path(), 998, 20);
        let path = result.expect("tee file written");
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("--- truncated at 998 bytes ---"));
        assert!(content.starts_with(&"\u{6F22}".repeat(332)));
    }

    #[test]
    fn test_cleanup_old_files() {
        let tmpdir = tempfile::tempdir().unwrap();
        let dir = tmpdir.path();
        for i in 0..25 {
            let filename = format!("{:010}_{}.log", 1000000 + i, "test");
            fs::write(dir.join(&filename), "content").unwrap();
        }
        cleanup_old_files(dir, 20);
        let remaining: Vec<_> = fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).collect();
        assert_eq!(remaining.len(), 20);
        for i in 0..5 {
            let filename = format!("{:010}_{}.log", 1000000 + i, "test");
            assert!(!dir.join(&filename).exists());
        }
    }

    #[test]
    fn test_has_recent_logs_detects_fresh_log() {
        let tmpdir = tempfile::tempdir().unwrap();
        fs::write(tmpdir.path().join("1755590000_cargo_test.log"), "x").unwrap();
        assert!(has_recent_logs(tmpdir.path(), SystemTime::now()));
    }

    #[test]
    fn test_has_recent_logs_ignores_old_logs() {
        let tmpdir = tempfile::tempdir().unwrap();
        fs::write(tmpdir.path().join("1_old.log"), "x").unwrap();
        let future = SystemTime::now() + std::time::Duration::from_secs(31 * 86_400);
        assert!(!has_recent_logs(tmpdir.path(), future));
    }

    #[test]
    fn test_has_recent_logs_ignores_non_log_files_and_missing_dir() {
        let tmpdir = tempfile::tempdir().unwrap();
        fs::write(tmpdir.path().join("notes.txt"), "x").unwrap();
        assert!(!has_recent_logs(tmpdir.path(), SystemTime::now()));
        assert!(!has_recent_logs(
            &tmpdir.path().join("missing"),
            SystemTime::now()
        ));
    }

    #[test]
    fn test_display_shell_path_preserves_simple_paths() {
        let path = PathBuf::from("/tmp/rtk/tee/123_cargo_test.log");
        assert_eq!(display_shell_path(&path), "/tmp/rtk/tee/123_cargo_test.log");
    }

    #[test]
    fn test_display_shell_path_quotes_paths_with_spaces() {
        let path = PathBuf::from("/tmp/rtk/Application Support/123_go_test.log");
        assert_eq!(
            display_shell_path(&path),
            "\"/tmp/rtk/Application Support/123_go_test.log\""
        );
    }

    #[test]
    fn test_display_shell_path_quotes_backslashes() {
        let path = PathBuf::from(r"/tmp/rtk/tee/path\segment.log");
        assert_eq!(
            display_shell_path(&path),
            r#""/tmp/rtk/tee/path\\segment.log""#
        );
    }

    #[test]
    fn test_display_shell_path_uses_home_var_for_home_paths_with_spaces() {
        let Some(home) = user_dirs::home() else {
            return;
        };
        let path = home
            .join("Library")
            .join("Application Support")
            .join("rtk")
            .join("tee")
            .join("123_go_test.log");

        assert_eq!(
            display_shell_path(&path),
            "\"$HOME/Library/Application Support/rtk/tee/123_go_test.log\""
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_msys_home_to_native_converts_drive_letter_path() {
        assert_eq!(
            msys_home_to_native("/c/Users/name"),
            Some(PathBuf::from(r"C:\Users\name"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn test_msys_home_to_native_converts_bare_drive_root() {
        assert_eq!(msys_home_to_native("/c"), Some(PathBuf::from(r"C:\")));
    }

    #[cfg(windows)]
    #[test]
    fn test_msys_home_to_native_rejects_non_msys_paths() {
        // A corporate/explicit HOME override already in native-ish form
        // (drive letter, not MSYS's bare "/c/..." shape) isn't MSYS-style;
        // the caller falls back to using it as-is rather than mangling it.
        assert_eq!(msys_home_to_native("C:/SPB_Data/Users/name"), None);
        // Not Windows-shaped at all (e.g. a plain Linux/macOS HOME).
        assert_eq!(msys_home_to_native("/home/name"), None);
    }

    #[test]
    fn test_display_path_resolves_against_home_var() {
        // The shell expands `~` and `$HOME` against its own HOME, so the
        // hint must be relative to that, not to the OS profile folder.
        let home = user_dirs::home().expect("test home").join("shell-home");
        let path = home.join("rtk").join("tee").join("123_test.log");
        user_env::with_path("HOME", Some(&home), || {
            assert_eq!(display_path(&path), "~/rtk/tee/123_test.log");
        });
    }

    #[test]
    fn test_display_path_ignores_empty_home_var() {
        let path = PathBuf::from("/opt/rtk/tee/123_test.log");
        user_env::with_vars(&[("HOME", Some(""))], || {
            assert_eq!(display_path(&path), path.display().to_string());
        });
    }

    #[cfg(windows)]
    #[test]
    fn test_display_path_accepts_msys_home_var() {
        let path = PathBuf::from(r"C:\Users\name\AppData\Local\rtk\tee\123_test.log");
        user_env::with_vars(&[("HOME", Some("/c/Users/name"))], || {
            assert_eq!(display_path(&path), "~/AppData/Local/rtk/tee/123_test.log");
            assert_eq!(
                display_shell_path(&path),
                "~/AppData/Local/rtk/tee/123_test.log"
            );
        });
    }
}
