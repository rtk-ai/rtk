//! MiniMax Code permission rules, read from the host's own `permission.json`
//! files so `rtk hook minimax` can stay silent when the original command
//! matches a deny or ask.
//!
//! The pinned rule source, matching MiniMax Code 0.7.10, is:
//! - `<data dir>/permission.json` (global)
//! - `<data dir>/agents/<agent>/permission.json` (every agent directory)
//! - `<data dir>/sessions/<session_id>/permission.json` when the hook payload
//!   carries a `session_id`
//!
//! `data dir` is `$MINIMAX_DATA_DIR`, then `$MAVIS_DATA_DIR`, then the data dir
//! inferred from `$MINIMAX_PLUGIN_ROOT` / `$PLUGIN_ROOT` (MiniMax strips the
//! data-dir variables from hook environments but sets the plugin root), then
//! `~/.minimax`. Both on-disk
//! formats are read: v1 string rules (`bash(git status)`, `bash(git:*)`) and
//! v2 `{ tool_name, matcher }` objects. A missing file is empty. A corrupt
//! file, an unsupported version, or a bash deny/ask rule whose matcher this
//! loader cannot interpret fails closed (the hook stays silent) so a rewrite
//! cannot bypass a rule MiniMax would still apply.

use super::init::minimax::resolve_minimax_dir;
use super::permissions::{PermissionVerdict, check_command_with_rules_and_prefixes};
use crate::core::config;
use serde_json::Value;
use std::fs;
use std::path::Path;

/// Session ids MiniMax accepts in a permission path (`^[a-z0-9_-]+$`, case
/// insensitive). Anything else is ignored so a payload cannot escape the
/// sessions directory.
fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Agent directory names MiniMax accepts (`^[a-z][a-z0-9_-]*$`).
fn is_safe_agent_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {
            chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        }
        _ => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LoadedRules {
    Ok {
        deny: Vec<String>,
        ask: Vec<String>,
        allow: Vec<String>,
    },
    /// A file could not be trusted; the hook must stay silent.
    Unhealthy,
}

/// Check `cmd` against MiniMax `permission.json` scopes. `session_id` is the
/// hook payload's `session_id`, when present.
pub(crate) fn check_minimax_command(cmd: &str, session_id: Option<&str>) -> PermissionVerdict {
    match load_minimax_rules(session_id) {
        LoadedRules::Unhealthy => PermissionVerdict::Ask,
        LoadedRules::Ok { deny, ask, allow } => {
            let (_, prefixes) = config::hook_rewrite_params();
            check_command_with_rules_and_prefixes(cmd, &deny, &ask, &allow, &prefixes)
        }
    }
}

/// Load MiniMax rules without a session (used by `rtk hook check --agent minimax`
/// and `load_rules_for`).
pub(crate) fn load_minimax_rules_for_host() -> (Vec<String>, Vec<String>, Vec<String>) {
    match load_minimax_rules(None) {
        LoadedRules::Ok { deny, ask, allow } => (deny, ask, allow),
        LoadedRules::Unhealthy => (Vec::new(), vec!["*".to_string()], Vec::new()),
    }
}

fn load_minimax_rules(session_id: Option<&str>) -> LoadedRules {
    let data_dir = match resolve_minimax_dir() {
        Ok(dir) => dir,
        Err(_) => {
            return LoadedRules::Ok {
                deny: Vec::new(),
                ask: Vec::new(),
                allow: Vec::new(),
            };
        }
    };
    load_minimax_rules_from(&data_dir, session_id)
}

fn load_minimax_rules_from(data_dir: &Path, session_id: Option<&str>) -> LoadedRules {
    let mut files = vec![data_dir.join("permission.json")];
    if let Ok(entries) = fs::read_dir(data_dir.join("agents")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !is_safe_agent_name(name) {
                continue;
            }
            files.push(entry.path().join("permission.json"));
        }
    }
    if let Some(id) = session_id
        .map(str::trim)
        .filter(|id| is_safe_session_id(id))
    {
        let sessions = data_dir.join("sessions");
        let path = sessions.join(id).join("permission.json");
        if path_is_inside(&sessions, &path) {
            files.push(path);
        }
    }

    let mut deny = Vec::new();
    let mut ask = Vec::new();
    let mut allow = Vec::new();
    for path in files {
        match read_permission_file(&path) {
            FileRead::Missing => {}
            FileRead::Unhealthy => return LoadedRules::Unhealthy,
            FileRead::Rules(rules) => {
                deny.extend(rules.deny);
                ask.extend(rules.ask);
                allow.extend(rules.allow);
            }
        }
    }
    LoadedRules::Ok { deny, ask, allow }
}

fn path_is_inside(root: &Path, path: &Path) -> bool {
    let Ok(root) = root
        .canonicalize()
        .or_else(|_| Ok::<_, std::io::Error>(root.to_path_buf()))
    else {
        return false;
    };
    let parent = path.parent().unwrap_or(path);
    match parent.canonicalize() {
        Ok(canon) => canon.starts_with(&root),
        Err(_) => path.starts_with(&root),
    }
}

struct BashPatterns {
    deny: Vec<String>,
    ask: Vec<String>,
    allow: Vec<String>,
}

enum FileRead {
    Missing,
    Unhealthy,
    Rules(BashPatterns),
}

fn read_permission_file(path: &Path) -> FileRead {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return FileRead::Missing,
        Err(_) => return FileRead::Unhealthy,
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => return FileRead::Unhealthy,
    };
    let Some(obj) = value.as_object() else {
        return FileRead::Unhealthy;
    };
    match obj.get("version") {
        None => extract_v1(obj),
        Some(Value::Number(n)) if n.as_u64() == Some(2) => extract_v2(obj),
        _ => FileRead::Unhealthy,
    }
}

fn extract_v1(obj: &serde_json::Map<String, Value>) -> FileRead {
    let mut rules = BashPatterns {
        deny: Vec::new(),
        ask: Vec::new(),
        allow: Vec::new(),
    };
    for (key, dest) in [
        ("deny", &mut rules.deny),
        ("ask", &mut rules.ask),
        ("allow", &mut rules.allow),
    ] {
        match bash_patterns_from_v1(obj.get(key), key != "allow") {
            Ok(patterns) => dest.extend(patterns),
            Err(()) => return FileRead::Unhealthy,
        }
    }
    FileRead::Rules(rules)
}

fn extract_v2(obj: &serde_json::Map<String, Value>) -> FileRead {
    let mut rules = BashPatterns {
        deny: Vec::new(),
        ask: Vec::new(),
        allow: Vec::new(),
    };
    for (key, dest) in [
        ("deny", &mut rules.deny),
        ("ask", &mut rules.ask),
        ("allow", &mut rules.allow),
    ] {
        match bash_patterns_from_v2(obj.get(key), key != "allow") {
            Ok(patterns) => dest.extend(patterns),
            Err(()) => return FileRead::Unhealthy,
        }
    }
    FileRead::Rules(rules)
}

/// Convert v1 string rules into bash command patterns. `fail_closed` is true
/// for deny/ask: an uninterpretable bash rule must not be skipped.
fn bash_patterns_from_v1(value: Option<&Value>, fail_closed: bool) -> Result<Vec<String>, ()> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Ok(Vec::new());
    };
    let mut patterns = Vec::new();
    for item in items {
        let Some(raw) = item.as_str() else { continue };
        match parse_v1_bash_pattern(raw) {
            Some(pattern) => patterns.push(pattern),
            None if fail_closed && is_bash_rule_name(raw) => return Err(()),
            None => {}
        }
    }
    Ok(patterns)
}

fn bash_patterns_from_v2(value: Option<&Value>, fail_closed: bool) -> Result<Vec<String>, ()> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(());
    };
    let mut patterns = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(());
        };
        let Some(tool) = obj.get("tool_name").and_then(Value::as_str) else {
            return Err(());
        };
        if tool != "bash" {
            continue;
        }
        match bash_pattern_from_v2_matcher(obj.get("matcher")) {
            Some(pattern) => patterns.push(pattern),
            None if fail_closed => return Err(()),
            None => {}
        }
    }
    Ok(patterns)
}

fn is_bash_rule_name(raw: &str) -> bool {
    raw == "bash" || raw.starts_with("bash(")
}

/// `bash` (whole tool) or `bash(pattern)`. Other tools are ignored.
fn parse_v1_bash_pattern(raw: &str) -> Option<String> {
    if raw == "bash" {
        return Some("*".to_string());
    }
    let rest = raw.strip_prefix("bash(")?;
    let content = rest.strip_suffix(')')?;
    if content.is_empty() {
        return Some("*".to_string());
    }
    Some(content.to_string())
}

fn bash_pattern_from_v2_matcher(matcher: Option<&Value>) -> Option<String> {
    let obj = matcher.and_then(Value::as_object)?;
    match obj.get("kind").and_then(Value::as_str) {
        Some("tool") => Some("*".to_string()),
        Some("command") => obj
            .get("pattern")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// Exposed for tests that want to pin matcher behaviour without file I/O.
#[cfg(test)]
pub(crate) fn minimax_pattern_matches(cmd: &str, pattern: &str) -> bool {
    super::permissions::command_matches_pattern(cmd, pattern)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::user_env;
    use tempfile::TempDir;

    fn with_data_dir<R>(data: &Path, f: impl FnOnce() -> R) -> R {
        user_env::with_vars(
            &[
                ("MINIMAX_DATA_DIR", Some(data.to_str().unwrap())),
                ("MAVIS_DATA_DIR", None),
            ],
            f,
        )
    }

    fn write(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    #[test]
    fn v1_deny_git_status_and_prefix() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("permission.json"),
            r#"{"deny":["bash(git status)","bash(git:*)"]}"#,
        );
        with_data_dir(temp.path(), || {
            assert_eq!(
                check_minimax_command("git status", None),
                PermissionVerdict::Deny
            );
            assert_eq!(
                check_minimax_command("git push", None),
                PermissionVerdict::Deny
            );
            assert_eq!(
                check_minimax_command("ls", None),
                PermissionVerdict::Default
            );
        });
    }

    #[test]
    fn v1_ask_is_ask() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("permission.json"),
            r#"{"ask":["bash(git status)"]}"#,
        );
        with_data_dir(temp.path(), || {
            assert_eq!(
                check_minimax_command("git status", None),
                PermissionVerdict::Ask
            );
            assert_eq!(
                check_minimax_command("git status --short", None),
                PermissionVerdict::Ask
            );
        });
    }

    #[test]
    fn session_and_agent_scopes_are_read() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("permission.json"),
            r#"{"allow":["bash(git:*)"]}"#,
        );
        write(
            &temp.path().join("agents/coder/permission.json"),
            r#"{"ask":["bash(git push)"]}"#,
        );
        write(
            &temp.path().join("sessions/s1/permission.json"),
            r#"{"deny":["bash(git status)"]}"#,
        );
        with_data_dir(temp.path(), || {
            assert_eq!(
                check_minimax_command("git status", Some("s1")),
                PermissionVerdict::Deny
            );
            assert_eq!(
                check_minimax_command("git push", Some("s1")),
                PermissionVerdict::Ask
            );
            // Without the session, the session deny is not applied.
            assert_eq!(
                check_minimax_command("git status", None),
                PermissionVerdict::Allow
            );
        });
    }

    #[test]
    fn v2_command_matcher_is_read() {
        let temp = TempDir::new().unwrap();
        write(
            &temp.path().join("permission.json"),
            r#"{"version":2,"deny":[{"tool_name":"bash","matcher":{"kind":"command","pattern":"git status"}}]}"#,
        );
        with_data_dir(temp.path(), || {
            assert_eq!(
                check_minimax_command("git status", None),
                PermissionVerdict::Deny
            );
        });
    }

    #[test]
    fn corrupt_file_fails_closed() {
        let temp = TempDir::new().unwrap();
        write(&temp.path().join("permission.json"), "{not json");
        with_data_dir(temp.path(), || {
            assert_eq!(
                check_minimax_command("git status", None),
                PermissionVerdict::Ask
            );
        });
    }

    #[test]
    fn hook_plugin_root_finds_rules_when_data_dir_env_is_absent() {
        let temp = TempDir::new().unwrap();
        let data = temp.path().join(".minimax");
        let plugin = data.join("plugins/rtk-rewrite");
        fs::create_dir_all(&plugin).unwrap();
        write(
            &data.join("permission.json"),
            r#"{"deny":["bash(git status)"]}"#,
        );
        user_env::with_vars(
            &[
                ("MINIMAX_DATA_DIR", None),
                ("MAVIS_DATA_DIR", None),
                (
                    "HOME",
                    Some(temp.path().join("other-home").to_str().unwrap()),
                ),
                ("MINIMAX_PLUGIN_ROOT", Some(plugin.to_str().unwrap())),
            ],
            || {
                assert_eq!(
                    check_minimax_command("git status", None),
                    PermissionVerdict::Deny
                );
            },
        );
    }

    #[test]
    fn prefix_and_exact_patterns_match_minimax_rows() {
        assert!(minimax_pattern_matches("git status", "git status"));
        assert!(minimax_pattern_matches("git status", "git:*"));
        assert!(minimax_pattern_matches("git push origin main", "git:*"));
        assert!(!minimax_pattern_matches("ls", "git:*"));
    }
}
