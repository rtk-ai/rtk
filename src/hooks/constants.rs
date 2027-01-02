pub const REWRITE_HOOK_FILE: &str = "rtk-rewrite.sh";
pub const GEMINI_HOOK_FILE: &str = "rtk-hook-gemini.sh";
pub const CLAUDE_DIR: &str = ".claude";
pub const HOOKS_SUBDIR: &str = "hooks";
pub const SETTINGS_JSON: &str = "settings.json";
pub const SETTINGS_LOCAL_JSON: &str = "settings.local.json";
pub const HOOKS_JSON: &str = "hooks.json";
pub const PRE_TOOL_USE_KEY: &str = "PreToolUse";
pub const POST_TOOL_USE_KEY: &str = "PostToolUse";
pub const SESSION_START_KEY: &str = "SessionStart";
pub const BEFORE_TOOL_KEY: &str = "BeforeTool";

/// Native Rust hook command for Claude Code (replaces rtk-rewrite.sh).
pub const CLAUDE_HOOK_COMMAND: &str = "rtk hook claude";
/// Tool matcher for the Claude Code PreToolUse rewrite hook.
pub const CLAUDE_PRE_MATCHER: &str = "Bash";
#[cfg(feature = "engine")]
/// Claude Code tool names per engine subject. A pipeline that registers no
/// rule for a subject must not spawn the hook for its tools, so the matcher
/// is composed from the subjects the resolved pipeline actually uses.
pub fn claude_tools_for_subject(subject: rtk_engine::block::Subject) -> &'static [&'static str] {
    use rtk_engine::block::Subject;
    match subject {
        Subject::Shell => &["Bash"],
        Subject::Read => &["Read"],
        Subject::Write => &["Write"],
        Subject::Edit => &["Edit"],
        Subject::Search => &["Grep", "Glob"],
        Subject::Web => &["WebFetch", "WebSearch"],
        Subject::Subagent => &["Task", "Agent"],
        Subject::Mcp => &["mcp__.*"],
        Subject::Any => &[
            "Bash",
            "Read",
            "Write",
            "Edit",
            "Grep",
            "Glob",
            "WebFetch",
            "WebSearch",
            "Task",
            "Agent",
        ],
        _ => &[],
    }
}

#[cfg(feature = "engine")]
/// `Subject::Any` order, so a composed matcher is stable regardless of the
/// order rules appear in the pipeline file.
const CLAUDE_TOOL_ORDER: &[&str] = &[
    "Bash",
    "Read",
    "Write",
    "Edit",
    "Grep",
    "Glob",
    "WebFetch",
    "WebSearch",
    "Task",
    "mcp__.*",
];

#[cfg(feature = "engine")]
/// Compose a Claude Code matcher from the subjects a pipeline uses. Returns
/// `None` when no subject maps to a tool, so the caller registers nothing.
pub fn claude_matcher(subjects: &[rtk_engine::block::Subject]) -> Option<String> {
    let mut tools: Vec<&'static str> = Vec::new();
    for subject in subjects {
        for tool in claude_tools_for_subject(*subject) {
            if !tools.contains(tool) {
                tools.push(tool);
            }
        }
    }
    if tools.is_empty() {
        return None;
    }
    tools.sort_by_key(|t| {
        CLAUDE_TOOL_ORDER
            .iter()
            .position(|o| o == t)
            .unwrap_or(usize::MAX)
    });
    Some(tools.join("|"))
}
/// Native Rust hook command for Trae.
pub const TRAE_HOOK_COMMAND: &str = "rtk hook trae";
/// Native Rust hook command for Codex CLI.
pub const CODEX_HOOK_COMMAND: &str = "rtk hook codex";
/// Native Rust hook command for Cursor (replaces rtk-rewrite.sh).
pub const CURSOR_HOOK_COMMAND: &str = "rtk hook cursor";
/// Native Rust hook command for Factory Droid.
pub const DROID_HOOK_COMMAND: &str = "rtk hook droid";
/// Native Rust hook command for Mistral Vibe.
pub const VIBE_HOOK_COMMAND: &str = "rtk hook vibe";

pub const CONFIG_DIR: &str = ".config";
pub const OPENCODE_SUBDIR: &str = "opencode";
pub const PLUGIN_SUBDIR: &str = "plugins";
pub const OPENCODE_PLUGIN_FILE: &str = "rtk.ts";

pub const CURSOR_DIR: &str = ".cursor";
/// The Trae tool name RTK's hook registers against.
pub const TRAE_RUN_COMMAND_MATCHER: &str = "RunCommand";
pub const TRAE_DIR: &str = ".trae";
pub const TRAE_CN_DIR: &str = ".trae-cn";
pub const CODEX_DIR: &str = ".codex";
pub const GEMINI_DIR: &str = ".gemini";

pub const GITHUB_DIR: &str = ".github";
pub const COPILOT_HOOK_FILE: &str = "rtk-rewrite.json";
pub const COPILOT_INSTRUCTIONS_FILE: &str = "copilot-instructions.md";
pub const COPILOT_USER_DIR: &str = ".copilot";
pub const COPILOT_HOME_ENV: &str = "COPILOT_HOME";

pub const PI_DIR: &str = ".pi/agent";
pub const PI_LOCAL_DIR: &str = ".pi";
pub const PI_EXTENSIONS_SUBDIR: &str = "extensions";
pub const PI_PLUGIN_FILE: &str = "rtk.ts";
/// Hidden ownership state stored beside the shared Pi/OMP extension.
pub const PI_AGENT_STATE_FILE: &str = ".rtk-agents";
pub const PI_CODING_AGENT_DIR_ENV: &str = "PI_CODING_AGENT_DIR";

/// Oh My Pi (OMP) home subdirectory (`$HOME/.omp/agent`) and project
/// subdirectory (`.omp`). OMP loads the same extension file as Pi through
/// its `legacy-pi-compat` layer, so both agents share `PI_EXTENSIONS_SUBDIR`
/// and `PI_PLUGIN_FILE`.
pub const OMP_DIR: &str = ".omp/agent";
pub const OMP_LOCAL_DIR: &str = ".omp";

/// Factory Droid config directory, joined onto the resolved home directory.
pub const DROID_DIR: &str = ".factory";
/// Canonical Droid hooks file (Droid's own /hooks UI reads and writes this).
pub const DROID_HOOKS_FILE: &str = "hooks.json";
/// Legacy nested hooks location (`.factory/hooks/hooks.json`), still read by
/// Droid when the root `hooks.json` is absent.
pub const DROID_HOOKS_SUBDIR: &str = "hooks";
/// Droid settings file. Its `hooks` key is a fallback config surface: Droid
/// merges `hooks.json` OVER it per event key, so a `PreToolUse` entry here is
/// silently ignored once `hooks.json` defines `PreToolUse`.
pub const DROID_SETTINGS_FILE: &str = "settings.json";
/// Tool matcher used by Droid for shell command execution.
pub const DROID_EXECUTE_MATCHER: &str = "Execute";
/// Environment variable Droid uses to override its HOME directory (the
/// `.factory` segment is appended to it): `$FACTORY_HOME_OVERRIDE/.factory`.
pub const DROID_HOME_ENV: &str = "FACTORY_HOME_OVERRIDE";

pub const HERMES_DIR: &str = ".hermes";
pub const HERMES_PLUGINS_SUBDIR: &str = "plugins";
pub const HERMES_PLUGIN_NAME: &str = "rtk-rewrite";
pub const HERMES_PLUGIN_INIT_FILE: &str = "__init__.py";
pub const HERMES_PLUGIN_MANIFEST_FILE: &str = "plugin.yaml";

/// MiniMax Code data directory under the home directory. Overridden by
/// `$MINIMAX_DATA_DIR`, then `$MAVIS_DATA_DIR` (the order minimax-code resolves them).
pub const MINIMAX_DIR: &str = ".minimax";
/// MiniMax Code scans `<data dir>/plugins/*` as its "local" plugin marketplace.
pub const MINIMAX_PLUGINS_SUBDIR: &str = "plugins";
/// Plugin package name; MiniMax requires it to equal the directory name.
pub const MINIMAX_PLUGIN_NAME: &str = "rtk-rewrite";
/// Author recorded in the plugin manifest and required by the ownership check.
pub const MINIMAX_PLUGIN_AUTHOR: &str = "rtk-ai";
pub const MINIMAX_PLUGIN_MANIFEST: &str = ".minimax-plugin/plugin.json";
pub const MINIMAX_PLUGIN_HOOKS: &str = "hooks/hooks.json";
pub const MINIMAX_PLUGIN_ICON: &str = "icon.png";

pub const VIBE_DIR: &str = ".vibe";
pub const VIBE_HOOKS_FILE: &str = "hooks.toml";
pub const VIBE_PROMPTS_SUBDIR: &str = "prompts";
pub const VIBE_PROMPT_FILE: &str = "rtk.md";
pub const VIBE_HOOK_NAME: &str = "rtk-rewrite";
pub const VIBE_BASH_MATCH: &str = "bash";

#[cfg(all(test, feature = "engine"))]
mod tests {
    use super::*;
    use rtk_engine::block::{Event, Subject};
    use rtk_engine::pipeline::{SiteKind, resolve};

    #[test]
    fn rtk_default_registers_bash_only() {
        let (resolved, _) = resolve(&[]);
        let subjects = resolved.subjects_used(SiteKind::Hook, Event::BeforeTool);
        assert_eq!(claude_matcher(&subjects).as_deref(), Some("Bash"));
    }

    #[test]
    fn a_read_rule_widens_the_pre_matcher() {
        assert_eq!(
            claude_matcher(&[Subject::Shell, Subject::Read]).as_deref(),
            Some("Bash|Read")
        );
    }

    #[test]
    fn subject_order_in_the_file_does_not_change_the_matcher() {
        assert_eq!(
            claude_matcher(&[Subject::Read, Subject::Shell]),
            claude_matcher(&[Subject::Shell, Subject::Read])
        );
    }

    #[test]
    fn posthook_subjects_reproduce_the_previous_post_matcher() {
        assert_eq!(
            claude_matcher(&[Subject::Shell, Subject::Read, Subject::Search, Subject::Web])
                .as_deref(),
            Some("Bash|Read|Grep|Glob|WebFetch|WebSearch")
        );
    }

    #[test]
    fn a_proxy_only_subject_registers_nothing() {
        assert!(claude_matcher(&[Subject::ToolResult, Subject::Cache]).is_none());
        assert!(claude_matcher(&[]).is_none());
    }
}
