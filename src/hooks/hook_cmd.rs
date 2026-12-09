//! Processes incoming hook calls from AI agents and rewrites commands on the fly.
//!
//! Uses `writeln!(stdout, ...)` instead of `println!` — accidental stdout/stderr
//! corrupts the JSON protocol (Claude Code bug #4669 silently disables the hook).

use super::constants::PRE_TOOL_USE_KEY;
use super::decision::{self, AskOwner, HookDecision};
use super::permissions::{self, PermissionVerdict};
use super::permissions_opencode;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::{self, Read, Write};

use crate::core::tracking::HookOutcome;
use crate::core::user_dirs;
use crate::core::user_env;
use crate::core::utils::strip_leading_bom;

#[cfg(feature = "engine")]
mod agent_pipeline;
#[cfg(feature = "engine")]
mod claude_pipeline;

const STDIN_CAP: usize = 1_048_576; // 1 MiB

fn read_stdin_limited() -> Result<String> {
    let mut input = String::new();
    io::stdin()
        .take((STDIN_CAP + 1) as u64)
        .read_to_string(&mut input)
        .context("Failed to read stdin")?;
    if input.len() > STDIN_CAP {
        anyhow::bail!("hook stdin exceeds {} byte limit", STDIN_CAP);
    }
    Ok(input)
}

// ── Copilot hook (VS Code + Copilot CLI) ──────────────────────

/// Format detected from the preToolUse JSON input.
enum HookFormat {
    /// VS Code Copilot Chat / Claude Code: `tool_name` + `tool_input.command`, supports `updatedInput`.
    /// If using the PreToolUse pascal case form, Copilot CLI also remaps its native `bash`/`powershell`
    /// runtime tool to `tool_name: "Bash"` for this schema and honors its `updatedInput`, live-verified
    /// on Linux+Windows 11 with Copilot CLI 1.0.73+ by rewriting a marker command end-to-end
    /// see <https://github.com/rtk-ai/rtk/pull/3179#issuecomment-5088268495>.
    VsCode { command: String },
    /// GitHub Copilot CLI's native schema: camelCase `toolName` + `toolArgs` (JSON string),
    /// supports `modifiedArgs` for transparent rewrite. `rtk init --copilot` no longer
    /// registers this schema (Copilot CLI honors the PascalCase `VsCode` schema on its
    /// own — registering both caused a redundant second hook invocation per tool call,
    /// see git history). Kept for installs that haven't re-run `rtk init --copilot` since
    /// upgrading, and as the schema JetBrains/IntelliJ's Copilot plugin uses under a
    /// different `toolName` value (`run_in_terminal`, not `bash` — see #2443/#3093).
    /// On Windows, Copilot CLI reports this schema's `toolName` as the unmapped runtime
    /// name `"powershell"` (#3178/#3179) — but since the `VsCode` schema above already
    /// works standalone there, that arm is legacy-only: relevant for un-upgraded installs,
    /// not exercised by a fresh `rtk init --copilot` on any platform.
    /// Carries the full parsed `toolArgs` object so we can rewrite `command` while preserving
    /// host-supplied metadata (description, initial_wait, mode, …) the tool requires.
    CopilotCli { command: String, args: Value },
    /// JetBrains Copilot IDE: only top-level deny decisions are honored, so
    /// rewrites must be returned as deny-with-suggestion responses.
    CopilotIde { command: String },
    /// Non-bash tool, already uses rtk, or unknown format — pass through silently.
    PassThrough,
}

/// Run the Copilot preToolUse hook.
/// Auto-detects VS Code Copilot Chat vs Copilot CLI format.
pub fn run_copilot() -> Result<()> {
    let input = read_stdin_limited()?;

    // Strip leading BOM(s) before trimming: some Windows hosts prepend UTF-8
    // BOMs to hook stdin (confirmed for Cursor), which serde_json rejects.
    let input = strip_leading_bom(&input).trim();
    if input.is_empty() {
        return Ok(());
    }

    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(io::stderr(), "[rtk hook] Failed to parse JSON input: {e}");
            return Ok(());
        }
    };

    match detect_format(&v) {
        HookFormat::VsCode { command } => handle_vscode(&command, &v),
        HookFormat::CopilotCli { command, args } => {
            for path in heal_legacy_copilot_configs() {
                audit_log("self_heal", &path.display().to_string(), "");
            }
            handle_copilot_cli(&command, &args)
        }
        HookFormat::CopilotIde { command } => handle_copilot_ide(&command),
        HookFormat::PassThrough => Ok(()),
    }
}

fn detect_format(v: &Value) -> HookFormat {
    // VS Code Copilot Chat / Claude Code: snake_case keys.
    // "run_in_terminal" is VS Code Copilot Chat's actual terminal tool name
    // (confirmed via live payload capture) — without it, detect_format falls
    // through to PassThrough and the hook never fires for VS Code Copilot Chat.
    // No separate Windows/"powershell" case is needed: Copilot CLI remaps both
    // `bash` and `powershell` to `tool_name: "Bash"` for this schema — already
    // handled below, live-confirmed (see the VsCode variant doc).
    if let Some(tool_name) = v.get("tool_name").and_then(|t| t.as_str()) {
        if matches!(
            tool_name,
            "runTerminalCommand" | "run_in_terminal" | "Bash" | "bash"
        ) && let Some(cmd) = v
            .pointer("/tool_input/command")
            .and_then(|c| c.as_str())
            .filter(|c| !c.is_empty())
        {
            return HookFormat::VsCode {
                command: cmd.to_string(),
            };
        }
        return HookFormat::PassThrough;
    }

    // Copilot CLI's native camelCase schema: toolName + toolArgs (JSON-encoded string).
    // The shell tool is "bash" on Unix and "powershell" on Windows.
    // Only reachable today via a not-yet-upgraded install's leftover camelCase
    // preToolUse registration (see the CopilotCli variant doc) or a host that
    // registers this schema itself, like JetBrains/IntelliJ's Copilot plugin
    // (toolName "run_in_terminal").
    if let Some(tool_name) = v.get("toolName").and_then(|t| t.as_str()) {
        if matches!(tool_name, "bash" | "powershell" | "run_in_terminal")
            && let Some(tool_args_str) = v.get("toolArgs").and_then(|t| t.as_str())
            && let Ok(tool_args) = serde_json::from_str::<Value>(tool_args_str)
            && let Some(cmd) = tool_args
                .get("command")
                .and_then(|c| c.as_str())
                .filter(|c| !c.is_empty())
        {
            return if tool_name == "run_in_terminal" {
                HookFormat::CopilotIde {
                    command: cmd.to_string(),
                }
            } else {
                HookFormat::CopilotCli {
                    command: cmd.to_string(),
                    args: tool_args,
                }
            };
        }
        return HookFormat::PassThrough;
    }

    HookFormat::PassThrough
}

fn heal_legacy_copilot_configs() -> Vec<std::path::PathBuf> {
    use super::constants::{COPILOT_HOOK_FILE, GITHUB_DIR, HOOKS_SUBDIR};

    let mut healed = Vec::new();
    let github = user_dirs::in_working_dir(GITHUB_DIR);
    let hooks_dir = github.join(HOOKS_SUBDIR);
    let project = hooks_dir.join(COPILOT_HOOK_FILE);
    // A project config reached through a symlink came with the repository:
    // reading it could block on whatever the link names, and healing it would
    // write there.
    if !github.is_symlink()
        && !hooks_dir.is_symlink()
        && std::fs::symlink_metadata(&project).is_ok_and(|meta| meta.is_file())
        && heal(&project)
    {
        healed.push(project);
    }
    if let Ok(dir) = super::init::copilot_user_dir() {
        let global = dir.join(HOOKS_SUBDIR).join(COPILOT_HOOK_FILE);
        if std::fs::metadata(&global).is_ok_and(|meta| meta.is_file()) && heal(&global) {
            healed.push(global);
        }
    }
    healed
}

// Exact camelCase entry written by pre-b754b85 `rtk init --copilot`; that
// stale registration is the only thing routing invocations into the
// CopilotCli arm above. Only this entry is removed — user additions stay.
fn legacy_camelcase_entry() -> Value {
    json!([{
        "type": "command",
        "bash": "rtk hook copilot",
        "powershell": "rtk hook copilot",
        "cwd": ".",
        "timeoutSec": 5
    }])
}

/// Rewrite `path` without the stale camelCase entry, when it holds one.
fn heal(path: &std::path::Path) -> bool {
    healed_config(path).is_some_and(|content| super::init::atomic_write(path, &content).is_ok())
}

/// The content `path` heals to, when it holds rtk's stale camelCase entry next
/// to the current one.
fn healed_config(path: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut config = serde_json::from_str::<Value>(&raw).ok()?;
    let hooks = config.get("hooks").and_then(|h| h.as_object())?;
    if hooks.get("preToolUse") != Some(&legacy_camelcase_entry()) {
        return None;
    }
    let pascalcase_still_registered = hooks
        .get("PreToolUse")
        .and_then(|p| p.as_array())
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|e| e.get("command").and_then(|c| c.as_str()) == Some("rtk hook copilot"))
        });
    if !pascalcase_still_registered {
        return None;
    }
    let hooks = config.get_mut("hooks").and_then(|h| h.as_object_mut())?;
    hooks.shift_remove("preToolUse");

    let stock = serde_json::from_str::<Value>(super::init::COPILOT_HOOK_JSON).ok();
    Some(if stock.is_some_and(|s| s == config) {
        super::init::COPILOT_HOOK_JSON.to_string()
    } else {
        let mut pretty = serde_json::to_string_pretty(&config).ok()?;
        pretty.push('\n');
        pretty
    })
}

/// The decision every hook applies -- [`decision::decide_for_agent_at`] -- plus
/// the recall bookkeeping the hook path performs for any command it does not
/// deny. `cwd` is the payload's working directory when the host reports one
/// (only the Claude Code hook does; see #3864).
///
/// `deny_rules` says whether RTK can show that nothing in a wrapped script
/// could escape a deny rule. Only Claude Code's own hook can
/// ([`decide_claude_hook_action`]); every other caller passes
/// [`permissions::DenyRules::Unattested`] and therefore never wraps.
fn decide_from_verdict(
    cmd: &str,
    verdict: PermissionVerdict,
    deny_rules: permissions::DenyRules,
    cwd: Option<&str>,
) -> HookDecision {
    if verdict == PermissionVerdict::Deny {
        return HookDecision::Deny;
    }
    crate::hooks::rewrite_cmd::track_tee_read(cmd);
    decision::decide_for_agent_at(cmd, verdict, deny_rules, cwd)
}

fn decide_hook_action(cmd: &str, host: permissions::Host, cwd: Option<&str>) -> HookDecision {
    decide_from_verdict(
        cmd,
        permissions::check_command_for(cmd, host),
        permissions::DenyRules::Unattested,
        cwd,
    )
}

/// [`decide_hook_action`] for Claude Code's own hook, the one host whose
/// settings RTK reads and whose hook asks explicitly for a wrap. Copilot
/// shares `Host::Claude` for its verdict but judges the returned command
/// itself, so it keeps [`decide_hook_action`].
fn decide_claude_hook_action(cmd: &str, cwd: Option<&str>) -> HookDecision {
    let permissions = permissions::check_claude_hook_command(cmd);
    if permissions.verdict == PermissionVerdict::Deny {
        return HookDecision::Deny;
    }
    crate::hooks::rewrite_cmd::track_tee_read(cmd);
    decision::decide_for_claude_hook_at(cmd, &permissions, cwd)
}

fn handle_vscode(cmd: &str, input: &Value) -> Result<()> {
    if let Some(output) = vscode_response(cmd, input) {
        let _ = writeln!(io::stdout(), "{output}");
    }
    Ok(())
}

fn vscode_response(cmd: &str, input: &Value) -> Option<Value> {
    vscode_response_from_decision(
        decide_hook_action(cmd, permissions::Host::Claude, None),
        cmd,
        input,
    )
}

/// Build the VS Code Copilot Chat / Copilot CLI (PascalCase compat) hook response.
///
/// Mirrors `process_claude_payload`: `permissionDecision: "allow"` is only ever
/// asserted for an explicit, user-configured Allow rule. Every other rewrite
/// (Default verdict or an explicit Ask rule) omits the field entirely, leaving
/// the host's own native prompt/allowlist flow in control — see #3037, where
/// asserting `"ask"` here made Copilot CLI 1.0.66+ force a blocking dialog with
/// no "remember" option on every rewritten command.
fn vscode_response_from_decision(
    decision: HookDecision,
    cmd: &str,
    input: &Value,
) -> Option<Value> {
    let (rewritten, allow) = match decision {
        HookDecision::Deny => {
            audit_log("deny", cmd, "");
            return None;
        }
        HookDecision::Defer => return None,
        HookDecision::AllowRewrite(r) => (r, true),
        HookDecision::AskRewrite(r, _) => (r, false),
    };

    audit_log("rewrite", cmd, &rewritten);

    Some(pre_tool_use_rewrite_output(
        input,
        &rewritten,
        allow.then_some("allow"),
    ))
}

fn handle_copilot_cli(cmd: &str, args: &Value) -> Result<()> {
    if let Some(response) = copilot_cli_response(cmd, args) {
        let _ = writeln!(io::stdout(), "{response}");
    }
    Ok(())
}

fn handle_copilot_ide(cmd: &str) -> Result<()> {
    if let Some(response) = copilot_ide_response_from_decision(
        decide_hook_action(cmd, permissions::Host::Claude, None),
        cmd,
    ) {
        let _ = writeln!(io::stdout(), "{response}");
    }
    Ok(())
}

fn copilot_ide_response_from_decision(decision: HookDecision, cmd: &str) -> Option<Value> {
    let reason = match decision {
        HookDecision::Defer => return None,
        HookDecision::Deny => {
            audit_log("deny", cmd, "");
            "Blocked by RTK permission rule".to_string()
        }
        HookDecision::AllowRewrite(rewritten) | HookDecision::AskRewrite(rewritten, _) => {
            audit_log("rewrite", cmd, &rewritten);
            format!("RTK token optimization: re-run this command as `{rewritten}` instead.")
        }
    };

    Some(json!({
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
    }))
}

fn copilot_cli_response(cmd: &str, args: &Value) -> Option<Value> {
    copilot_cli_response_from_decision(
        args,
        decide_hook_action(cmd, permissions::Host::Claude, None),
        cmd,
    )
}

fn copilot_cli_response_from_decision(
    args: &Value,
    decision: HookDecision,
    cmd: &str,
) -> Option<Value> {
    let (rewritten, allow) = match decision {
        HookDecision::Deny => {
            audit_log("deny", cmd, "");
            return None;
        }
        HookDecision::Defer => return None,
        HookDecision::AllowRewrite(r) => (r, true),
        HookDecision::AskRewrite(r, _) => (r, false),
    };

    audit_log("rewrite", cmd, &rewritten);

    let mut modified = args.clone();
    if let Some(obj) = modified.as_object_mut() {
        obj.insert("command".into(), Value::String(rewritten));
    }

    let mut response = json!({
        "permissionDecisionReason": "RTK auto-rewrite",
        "modifiedArgs": modified,
    });
    if allow {
        response["permissionDecision"] = json!("allow");
    }
    Some(response)
}

// ── Gemini hook ───────────────────────────────────────────────

/// Run the Gemini CLI BeforeTool hook.
pub fn run_gemini() -> Result<()> {
    let input = read_stdin_limited()?;
    let output = run_gemini_inner(&input).context("Failed to parse hook input as JSON")?;
    let _ = writeln!(io::stdout(), "{output}");
    Ok(())
}

/// Parse the Gemini BeforeTool stdin payload, decide (against the real,
/// on-disk Gemini settings), and render the response JSON — no stdin/stdout
/// I/O. Used by `run_gemini` itself (not just tests), so a regression here
/// (e.g. dropping the BOM strip) fails for real rather than only in a
/// duplicate test copy.
fn run_gemini_inner(input: &str) -> serde_json::Result<String> {
    run_gemini_inner_impl(input, |cmd| {
        decide_hook_action(cmd, permissions::Host::Gemini, None)
    })
}

/// Same parse/render path as `run_gemini_inner`, but with the permission
/// decision driven by explicit rule slices instead of `~/.gemini/settings.json`
/// — lets tests exercise the real BOM-stripping/parsing logic without
/// depending on (or being broken by) whatever is on disk at HOME.
#[cfg(test)]
fn run_gemini_inner_with_rules(
    input: &str,
    deny: &[String],
    ask: &[String],
    allow: &[String],
) -> serde_json::Result<String> {
    run_gemini_inner_impl(input, |cmd| {
        decide_from_verdict(
            cmd,
            permissions::check_command_with_rules(cmd, deny, ask, allow),
            permissions::DenyRules::Unattested,
            None,
        )
    })
}

fn run_gemini_inner_impl(
    input: &str,
    decide: impl Fn(&str) -> HookDecision,
) -> serde_json::Result<String> {
    let input = strip_leading_bom(input);
    let json: Value = serde_json::from_str(input)?;

    let tool_name = json.get("tool_name").and_then(|v| v.as_str()).unwrap_or("");
    if tool_name != "run_shell_command" {
        return Ok(gemini_json("allow", None));
    }

    let cmd = json
        .pointer("/tool_input/command")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if cmd.is_empty() {
        return Ok(gemini_json("allow", None));
    }

    Ok(match decide(cmd) {
        HookDecision::Deny => {
            r#"{"decision":"deny","reason":"Blocked by RTK permission rule"}"#.to_string()
        }
        HookDecision::AllowRewrite(ref rewritten) => {
            audit_log("rewrite", cmd, rewritten);
            gemini_json("allow", Some(rewritten))
        }
        HookDecision::AskRewrite(ref rewritten, _) => {
            audit_log("ask", cmd, rewritten);
            gemini_json("ask_user", Some(rewritten))
        }
        HookDecision::Defer => gemini_json("ask_user", None),
    })
}

// ── Google Antigravity hook ───────────────────────────────────

/// Run the Google Antigravity PreToolUse hook.
///
/// Antigravity PreToolUse hook contract:
/// - stdin: JSON with `toolCall: { name: "run_command", args: { CommandLine: "..." } }`
/// - Passthrough: emit `{"decision": "allow"}`
/// - Rewrite: emit `{"decision": "allow", "reason": "...", "overwrite": { "CommandLine": "..." }}`
/// - Deny: emit `{"decision": "deny", "reason": "..."}`
///
/// Fail-open design: invalid JSON, non-command tools, or unparseable payloads
/// emit `{"decision": "allow"}` so RTK never blocks agent operations.
pub fn run_antigravity(event: Option<&str>) -> Result<()> {
    let output = match event {
        Some(crate::hooks::constants::SESSION_START_KEY) => antigravity_session_start(),
        _ => {
            let input = read_stdin_limited()?;
            run_antigravity_inner(&input)
        }
    };
    let _ = writeln!(io::stdout(), "{output}");
    Ok(())
}

fn antigravity_session_start() -> Value {
    #[cfg(feature = "engine")]
    if let Some(output) = crate::hooks::session_start::response_for("antigravity")
        && let Ok(value) = serde_json::from_str::<Value>(&output)
    {
        return value;
    }
    json!({})
}

fn run_antigravity_inner(input: &str) -> Value {
    let input = strip_leading_bom(input).trim();
    if input.is_empty() {
        return json!({ "decision": "allow" });
    }

    let parsed: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(_) => return json!({ "decision": "allow" }),
    };

    #[cfg(feature = "engine")]
    if let Some(output) = antigravity_pipeline(&parsed) {
        return output;
    }

    let tool_name = parsed
        .pointer("/toolCall/name")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if tool_name != "run_command" {
        return json!({ "decision": "allow" });
    }

    let cmd = parsed
        .pointer("/toolCall/args/CommandLine")
        .or_else(|| parsed.pointer("/toolCall/args/command"))
        .or_else(|| parsed.pointer("/toolCall/args/cmd"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if cmd.is_empty() {
        return json!({ "decision": "allow" });
    }

    match decide_hook_action(cmd, permissions::Host::Antigravity, None) {
        HookDecision::Deny => json!({
            "decision": "deny",
            "reason": "Blocked by RTK permission rule"
        }),
        HookDecision::AllowRewrite(ref rewritten) | HookDecision::AskRewrite(ref rewritten, _) => {
            audit_log("rewrite", cmd, rewritten);
            json!({
                "decision": "allow",
                "reason": "Rewritten by rtk for token optimization.",
                "overwrite": {
                    "CommandLine": rewritten
                }
            })
        }
        HookDecision::Defer => json!({ "decision": "allow" }),
    }
}

#[cfg(feature = "engine")]
fn antigravity_pipeline(v: &Value) -> Option<Value> {
    use agent_pipeline::Gate;
    let profile = rtk_engine::harness::profile("antigravity")?;
    let tool_name = v.pointer("/toolCall/name").and_then(Value::as_str)?;
    let input = v.pointer("/toolCall/args").cloned().unwrap_or(Value::Null);
    agent_pipeline::prepare(profile, v, &input);
    match agent_pipeline::gate_call(profile, v, tool_name, input) {
        Gate::Continue => None,
        Gate::Leave { .. } => Some(json!({ "decision": "allow" })),
        Gate::Stop { message, .. } => Some(json!({ "decision": "deny", "reason": message })),
        Gate::Swap { command, .. } => Some(json!({
            "decision": "allow",
            "reason": "Rewritten by rtk for token optimization.",
            "overwrite": { "CommandLine": command }
        })),
    }
}

// ── Vibe hook ─────────────────────────────────────────────────

/// Run the Mistral Vibe CLI pre_tool hook.
///
/// Vibe hook contract (<https://docs.mistral.ai/vibe/code/cli/hooks>):
/// - stdin: JSON with `tool_name`, `tool_input`, `hook_event_name`, etc.
/// - Passthrough: exit 0 with empty stdout.
/// - Rewrite: emit `{"hook_specific_output": {"tool_input": {"command": "..."}}}`.
/// - Deny: emit `{"decision": "deny", "reason": "..."}`.
pub fn run_vibe() -> Result<()> {
    run_vibe_from(read_stdin_limited)
}

#[cfg(feature = "engine")]
const VIBE_SESSION_START: &str = "session_start";

#[cfg(feature = "engine")]
fn names_event(input: &str, name: &str) -> bool {
    serde_json::from_str::<Value>(strip_leading_bom(input))
        .ok()
        .and_then(|v| {
            v.get("hook_event_name")?
                .as_str()
                .map(|event| event == name)
        })
        .unwrap_or(false)
}

fn run_vibe_from(read_input: impl FnOnce() -> Result<String>) -> Result<()> {
    let input = read_input()?;
    #[cfg(feature = "engine")]
    if !names_event(&input, VIBE_SESSION_START)
        && let Some(message) = crate::hooks::session_start::throttled_keepalive(
            "vibe",
            std::time::Duration::from_secs(300),
        )
    {
        let _ = writeln!(io::stderr(), "{message}");
    }
    if let Some(output) = run_vibe_inner(&input) {
        let _ = writeln!(io::stdout(), "{output}");
    }
    Ok(())
}

fn run_vibe_inner(input: &str) -> Option<String> {
    let input = strip_leading_bom(input);
    let json: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(io::stderr(), "[rtk hook] Failed to parse JSON input: {e}");
            return None;
        }
    };

    #[cfg(feature = "engine")]
    if let Some(handled) = vibe_pipeline(&json) {
        return match handled {
            agent_pipeline::Handled::Emit(output) => Some(output),
            agent_pipeline::Handled::Silent => None,
        };
    }
    if !is_pre_tool_event(&json, "pre_tool") {
        return None;
    }

    let tool_name = json.get("tool_name").and_then(|v| v.as_str()).unwrap_or("");
    // Vibe's Unified Harness namespaces the shell tool as `file_system.bash`.
    if !matches!(tool_name, "bash" | "file_system.bash") {
        return None;
    }

    let cmd = json
        .pointer("/tool_input/command")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if cmd.is_empty() {
        return None;
    }

    match decide_hook_action(cmd, permissions::Host::Vibe, None) {
        HookDecision::Deny => {
            audit_log("deny", cmd, "");
            Some(r#"{"decision":"deny","reason":"Blocked by RTK permission rule"}"#.to_string())
        }
        HookDecision::AllowRewrite(ref rewritten) | HookDecision::AskRewrite(ref rewritten, _) => {
            audit_log("rewrite", cmd, rewritten);
            Some(vibe_rewrite_json(rewritten))
        }
        HookDecision::Defer => None,
    }
}

fn vibe_rewrite_json(rewritten: &str) -> String {
    serde_json::json!({
        "hook_specific_output": {
            "tool_input": { "command": rewritten }
        },
        "system_message": format!("rtk: rewrote to `{}`", rewritten),
    })
    .to_string()
}

#[cfg(feature = "engine")]
fn vibe_pipeline(v: &Value) -> Option<agent_pipeline::Handled> {
    use agent_pipeline::{Gate, Handled};
    match v.get("hook_event_name").and_then(Value::as_str) {
        Some("post_tool") => return Some(vibe_posthook(v)),
        Some(VIBE_SESSION_START) => {
            return Some(match crate::hooks::session_start::response_for("vibe") {
                Some(output) => Handled::Emit(output),
                None => Handled::Silent,
            });
        }
        _ => {}
    }
    if !is_pre_tool_event(v, "pre_tool") {
        return None;
    }
    let profile = rtk_engine::harness::profile("vibe")?;
    let tool_name = v.get("tool_name").and_then(Value::as_str)?;
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    agent_pipeline::prepare(profile, v, &input);
    match agent_pipeline::gate_call(profile, v, tool_name, input.clone()) {
        Gate::Continue => None,
        Gate::Leave { .. } => Some(Handled::Silent),
        Gate::Stop { message, .. } => Some(Handled::Emit(
            json!({ "decision": "deny", "reason": message }).to_string(),
        )),
        Gate::Swap { command, .. } => Some(Handled::Emit(
            json!({
                "hook_specific_output": {
                    "tool_input": agent_pipeline::with_command(&input, &command)
                },
                "system_message": format!("rtk: rewrote to `{command}`"),
            })
            .to_string(),
        )),
    }
}

fn gemini_json(decision: &str, rewrite: Option<&str>) -> String {
    let mut output = serde_json::json!({ "decision": decision });
    if let Some(cmd) = rewrite {
        output["hookSpecificOutput"] = serde_json::json!({ "tool_input": { "command": cmd } });
    }
    output.to_string()
}

#[cfg(feature = "engine")]
fn vibe_posthook(v: &Value) -> agent_pipeline::Handled {
    use agent_pipeline::Handled;
    let Some(profile) = rtk_engine::harness::profile("vibe") else {
        return Handled::Silent;
    };
    let Some(tool_name) = v.get("tool_name").and_then(Value::as_str) else {
        return Handled::Silent;
    };
    let Some(text) = v.get("tool_output_text").and_then(Value::as_str) else {
        return Handled::Silent;
    };
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    let input = agent_pipeline::normalise_input(profile.map_tool(tool_name), &input);
    agent_pipeline::prepare(profile, v, &input);
    let duration = v.get("duration_ms").and_then(Value::as_u64).unwrap_or(0);
    match crate::hooks::posthook::run_text("vibe", tool_name, &input, text, duration) {
        Some(composed) => Handled::Emit(
            json!({
                "decision": "deny",
                "reason": composed,
                "system_message": format!(
                    "rtk: compressed {} output ({} -> {} tokens)",
                    tool_name,
                    crate::core::tracking::estimate_tokens(text),
                    crate::core::tracking::estimate_tokens(&composed)
                ),
            })
            .to_string(),
        ),
        None => Handled::Silent,
    }
}

// ── Audit logging ─────────────────────────────────────────────

/// Best-effort audit log when RTK_HOOK_AUDIT=1.
fn audit_log(action: &str, original: &str, rewritten: &str) {
    if user_env::var("RTK_HOOK_AUDIT").as_deref() != Some("1") {
        return;
    }
    let _ = audit_log_inner(action, original, rewritten);
}

/// Escape newlines to prevent log-line injection in the pipe-delimited audit log.
fn sanitize_log_field(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn audit_log_inner(action: &str, original: &str, rewritten: &str) -> Option<()> {
    let home = user_dirs::home()?;
    let dir = home.join(".local").join("share").join("rtk");
    crate::core::utils::create_private_dir(&dir).ok()?;
    let path = dir.join("hook-audit.log");
    let mut file = crate::core::utils::open_private(
        std::fs::OpenOptions::new().create(true).append(true),
        &path,
    )
    .ok()?;
    let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
    writeln!(
        file,
        "{} | {} | {} | {}",
        ts,
        action,
        sanitize_log_field(original),
        sanitize_log_field(rewritten)
    )
    .ok()
}

// ── Claude Code native hook ────────────────────────────────────

#[derive(Debug)]
enum PayloadAction {
    Rewrite {
        cmd: String,
        rewritten: String,
        decision: HookOutcome,
        output: Value,
    },
    Skip {
        decision: HookOutcome,
        reason: &'static str,
        cmd: String,
    },
    Ignore,
}

/// The `permissionDecisionReason` for a plain rewrite RTK auto-applies.
const RTK_AUTO_REWRITE_REASON: &str = "RTK auto-rewrite";

/// The `permissionDecisionReason` for an ask the hook owns instead of leaving the
/// verdict to the host's own rules. It names no command.
const HOOK_ASK_REASON: &str =
    "RTK can't confirm this command is allowed under the host's rules, so it needs your review.";

fn pre_tool_use_rewrite_output(
    v: &Value,
    rewritten: &str,
    permission_decision: Option<&str>,
) -> Value {
    let mut updated_input = v.get("tool_input").cloned().unwrap_or_else(|| json!({}));
    if let Some(obj) = updated_input.as_object_mut() {
        obj.insert("command".into(), Value::String(rewritten.to_string()));
    }

    let mut hook_output = json!({
        "hookEventName": PRE_TOOL_USE_KEY,
        "permissionDecisionReason": RTK_AUTO_REWRITE_REASON,
        "updatedInput": updated_input
    });
    if let Some(decision) = permission_decision {
        hook_output["permissionDecision"] = Value::String(decision.to_string());
    }

    json!({ "hookSpecificOutput": hook_output })
}

fn process_claude_payload(v: &Value) -> PayloadAction {
    let cmd = match v
        .pointer("/tool_input/command")
        .and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
    {
        Some(c) => c,
        None => return PayloadAction::Ignore,
    };

    let cwd = v.get("cwd").and_then(Value::as_str);
    process_claude_payload_from_decision(v, cmd, decide_claude_hook_action(cmd, cwd))
}

/// Pure core of `process_claude_payload`, taking the hook decision directly so the
/// full Allow/Ask/Deny/Defer matrix is unit-testable without depending on real
/// permission config files — mirrors the `copilot_cli_response_from_decision`/
/// `droid_response_from_decision` split already used elsewhere in this file.
fn process_claude_payload_from_decision(
    v: &Value,
    cmd: &str,
    decision: HookDecision,
) -> PayloadAction {
    let (rewritten, permission_decision, outcome) = match decision {
        HookDecision::Deny => {
            return PayloadAction::Skip {
                decision: HookOutcome::Deny,
                reason: "skip:deny_rule",
                cmd: cmd.to_string(),
            };
        }
        HookDecision::Defer => {
            return PayloadAction::Skip {
                decision: HookOutcome::Defer,
                reason: "skip:defer",
                cmd: cmd.to_string(),
            };
        }
        HookDecision::AllowRewrite(r) => (r, Some("allow"), HookOutcome::Allow),
        HookDecision::AskRewrite(r, AskOwner::Host) => (r, None, HookOutcome::Ask),
        // The host would judge the command RTK built, not the parts inside it
        // (a fish wrap is one `rtk run` command), so the hook asks itself, with
        // the review reason.
        HookDecision::AskRewrite(r, AskOwner::Hook) => {
            let mut output = pre_tool_use_rewrite_output(v, &r, Some("ask"));
            output["hookSpecificOutput"]["permissionDecisionReason"] = json!(HOOK_ASK_REASON);
            return PayloadAction::Rewrite {
                cmd: cmd.to_string(),
                rewritten: r,
                decision: HookOutcome::Ask,
                output,
            };
        }
    };

    PayloadAction::Rewrite {
        cmd: cmd.to_string(),
        output: pre_tool_use_rewrite_output(v, &rewritten, permission_decision),
        rewritten,
        decision: outcome,
    }
}

/// Pull the fields `log_hook_decision` needs out of the raw PreToolUse payload.
/// `None` when `session_id`/`tool_use_id` are absent — both are required to join
/// back to the transcript later, so there's nothing useful to log without them.
/// Split out from `log_hook_decision` so this extraction is unit-testable without
/// touching the tracking DB.
fn hook_log_fields(v: &Value) -> Option<(&str, &str, &str)> {
    let session_id = v.get("session_id").and_then(|s| s.as_str())?;
    let tool_use_id = v.get("tool_use_id").and_then(|s| s.as_str())?;
    let project_path = v.get("cwd").and_then(|c| c.as_str()).unwrap_or("");
    Some((session_id, tool_use_id, project_path))
}

/// Log the real hook decision to the tracking DB, keyed by the transcript's
/// `tool_use_id`, so `rtk discover` can later read ground truth about historical
/// hook coverage instead of re-deriving a guess from today's hook-install state.
///
/// Best-effort only — a tracking failure must never affect the hook's real output
/// (fallback pattern from `rust-patterns.md`): this is a side channel, not the
/// hook's actual job.
fn log_hook_decision(v: &Value, cmd: &str, decision: HookOutcome, rewritten: Option<&str>) {
    let Some((session_id, tool_use_id, project_path)) = hook_log_fields(v) else {
        return;
    };

    let Ok(tracker) = crate::core::tracking::Tracker::new() else {
        return;
    };
    if let Err(e) = tracker.record_hook_decision(
        session_id,
        tool_use_id,
        project_path,
        cmd,
        decision,
        rewritten,
        env!("CARGO_PKG_VERSION"),
    ) && !crate::core::db::every_write_would_fail(&e)
    {
        let _ = writeln!(
            io::stderr(),
            "[rtk hook] hook_decisions logging failed: {e}"
        );
    }
}

/// Run the Claude Code PreToolUse hook natively.
pub fn run_claude() -> Result<()> {
    #[cfg(feature = "engine")]
    let input = claude_pipeline::read_payload()?;
    #[cfg(not(feature = "engine"))]
    let input = read_stdin_limited()?;
    #[cfg(feature = "engine")]
    let raw_len = input.len();

    let input = strip_leading_bom(&input).trim();
    if input.is_empty() {
        return Ok(());
    }

    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(io::stderr(), "[rtk hook] Failed to parse JSON input: {e}");
            return Ok(());
        }
    };

    #[cfg(feature = "engine")]
    if claude_pipeline::handle(&v, raw_len)? {
        return Ok(());
    }

    match process_claude_payload(&v) {
        PayloadAction::Rewrite {
            cmd,
            rewritten,
            decision,
            output,
        } => {
            // Write the response Claude Code is synchronously blocked on FIRST.
            // `log_hook_decision` is a best-effort side channel (see its own doc
            // comment: "a tracking failure must never affect the hook's real
            // output") that opens a SQLite connection with a 5s busy_timeout — on
            // lock contention (concurrent hook invocations sharing the default
            // history.db) that write can block for real seconds. Since this fires
            // on every single Bash tool call now (not just RTK-covered ones), that
            // latency must never sit in front of the response, or it directly
            // stalls the tool call it's supposedly just logging.
            let _ = writeln!(io::stdout(), "{output}");
            audit_log("rewrite", &cmd, &rewritten);
            log_hook_decision(&v, &cmd, decision, Some(&rewritten));
        }
        PayloadAction::Skip {
            decision,
            cmd,
            reason,
        } => {
            // `rtk hook audit`'s skip-breakdown groups by a "skip:<reason>" prefix
            // (see hook_audit_cmd.rs). Carry the reason separately from the
            // decision so distinct defer causes remain diagnosable.
            //
            // Skip has no stdout response to write (Claude Code falls through to
            // its own native handling), but log_hook_decision is still deferred to
            // last for the same reason as the Rewrite arm above: it must never be
            // what a Bash tool call is waiting on.
            audit_log(reason, &cmd, "");
            log_hook_decision(&v, &cmd, decision, None);
        }
        PayloadAction::Ignore => {}
    }

    Ok(())
}

#[cfg(test)]
fn run_claude_inner(input: &str) -> Option<String> {
    let input = strip_leading_bom(input);
    let v: Value = serde_json::from_str(input).ok()?;
    match process_claude_payload(&v) {
        PayloadAction::Rewrite { output, .. } => Some(output.to_string()),
        _ => None,
    }
}

// ── Trae native hook ───────────────────────────────────────────

struct TraeRewrite {
    original: String,
    rewritten: String,
    output: Value,
}

fn process_trae_payload(v: &Value) -> Option<TraeRewrite> {
    if v.get("tool_name").and_then(Value::as_str) != Some("RunCommand") {
        return None;
    }

    let command = v
        .pointer("/tool_input/command")
        .and_then(Value::as_str)
        .filter(|command| !command.is_empty())?;
    let rewritten = match decide_hook_action(command, permissions::Host::Trae, None) {
        HookDecision::AllowRewrite(rewritten) | HookDecision::AskRewrite(rewritten, _) => rewritten,
        HookDecision::Deny | HookDecision::Defer => return None,
    };

    let mut updated_input = v.get("tool_input")?.clone();
    updated_input
        .as_object_mut()?
        .insert("command".into(), Value::String(rewritten.clone()));

    Some(TraeRewrite {
        original: command.to_string(),
        rewritten,
        output: json!({
            "hookSpecificOutput": {
                "hookEventName": PRE_TOOL_USE_KEY,
                "updatedInput": updated_input
            }
        }),
    })
}

/// Run the Trae PreToolUse hook natively.
///
/// Trae owns the command permission decision. RTK only returns an updated input
/// when it can safely rewrite a `RunCommand` command.
pub fn run_trae() -> Result<()> {
    let input = read_stdin_limited()?;
    let input = strip_leading_bom(&input).trim();
    if input.is_empty() {
        return Ok(());
    }

    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(io::stderr(), "[rtk hook] Failed to parse JSON input: {e}");
            return Ok(());
        }
    };

    if let Some(rewrite) = process_trae_payload(&v) {
        audit_log("rewrite", &rewrite.original, &rewrite.rewritten);
        let _ = writeln!(io::stdout(), "{}", rewrite.output);
    }

    Ok(())
}

#[cfg(test)]
fn run_trae_inner(input: &str) -> Option<String> {
    let v: Value = serde_json::from_str(input).ok()?;
    process_trae_payload(&v).map(|rewrite| rewrite.output.to_string())
}

// ── Codex CLI native hook ─────────────────────────────────────

fn is_supported_codex_permission_mode(v: &Value) -> bool {
    matches!(
        v.get("permission_mode").and_then(Value::as_str),
        Some("default" | "acceptEdits" | "plan" | "dontAsk" | "bypassPermissions")
    )
}

fn process_codex_payload(v: &Value) -> PayloadAction {
    if v.get("hook_event_name").and_then(Value::as_str) != Some(PRE_TOOL_USE_KEY)
        || !matches!(
            v.get("tool_name").and_then(Value::as_str),
            Some("Bash" | "bash")
        )
    {
        return PayloadAction::Ignore;
    }

    let cmd = match v
        .pointer("/tool_input/command")
        .and_then(Value::as_str)
        .filter(|cmd| !cmd.is_empty())
    {
        Some(cmd) => cmd,
        None => return PayloadAction::Ignore,
    };

    // Codex deliberately includes this field in every hook event. Fail open
    // for missing or future modes instead of assuming their approval semantics.
    if !is_supported_codex_permission_mode(v) {
        return PayloadAction::Skip {
            decision: HookOutcome::Defer,
            reason: "skip:unsupported_permission_mode",
            cmd: cmd.to_string(),
        };
    }

    if crate::discover::lexer::contains_unattestable_construct(cmd) {
        return PayloadAction::Skip {
            decision: HookOutcome::Defer,
            reason: "skip:defer",
            cmd: cmd.to_string(),
        };
    }

    process_codex_payload_from_decision(
        v,
        cmd,
        decide_hook_action(cmd, permissions::Host::Codex, None),
    )
}

fn process_codex_payload_from_decision(
    v: &Value,
    cmd: &str,
    decision: HookDecision,
) -> PayloadAction {
    let (rewritten, outcome) = match decision {
        HookDecision::AllowRewrite(rewritten) => (rewritten, HookOutcome::Allow),
        HookDecision::AskRewrite(rewritten, _) => (rewritten, HookOutcome::Ask),
        HookDecision::Deny => {
            return PayloadAction::Skip {
                decision: HookOutcome::Deny,
                reason: "skip:deny_rule",
                cmd: cmd.to_string(),
            };
        }
        HookDecision::Defer => {
            return PayloadAction::Skip {
                decision: HookOutcome::Defer,
                reason: "skip:no_rewrite",
                cmd: cmd.to_string(),
            };
        }
    };

    // Both AllowRewrite and AskRewrite require protocol-level allow: Codex
    // cannot accept updatedInput with ask or an omitted permissionDecision.
    // The internal outcome remains Ask for Default, not an RTK auto-approval.
    // Its runtime applies the replacement before native approval and sandbox
    // checks, so this is a protocol-level allow rather than RTK approving the
    // command. Those checks inspect the rewritten argv, however, and Codex's
    // safe/dangerous-command classifiers do not currently unwrap `rtk`. This
    // can add prompts for known-safe commands and obscure classifier signals
    // for wrapped mutating commands such as git push. Keep the passthrough gates
    // above conservative and revisit this boundary whenever coverage expands.
    PayloadAction::Rewrite {
        cmd: cmd.to_string(),
        output: pre_tool_use_rewrite_output(v, &rewritten, Some("allow")),
        decision: outcome,
        rewritten,
    }
}

/// Run the Codex CLI PreToolUse hook natively.
pub fn run_codex() -> Result<()> {
    let input = match read_stdin_limited() {
        Ok(input) => input,
        Err(e) => {
            let _ = writeln!(io::stderr(), "[rtk hook] Failed to read JSON input: {e}");
            return Ok(());
        }
    };
    let input = strip_leading_bom(&input).trim();
    if input.is_empty() {
        return Ok(());
    }

    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(io::stderr(), "[rtk hook] Failed to parse JSON input: {e}");
            return Ok(());
        }
    };

    #[cfg(feature = "engine")]
    if let Some(handled) = codex_pipeline(&v) {
        if let agent_pipeline::Handled::Emit(output) = handled {
            let _ = writeln!(io::stdout(), "{output}");
        }
        return Ok(());
    }

    match process_codex_payload(&v) {
        PayloadAction::Rewrite {
            cmd,
            rewritten,
            output,
            ..
        } => {
            audit_log("rewrite", &cmd, &rewritten);
            let _ = writeln!(io::stdout(), "{output}");
        }
        PayloadAction::Skip { cmd, reason, .. } => audit_log(reason, &cmd, ""),
        PayloadAction::Ignore => {}
    }

    Ok(())
}

#[cfg(feature = "engine")]
fn codex_pipeline(v: &Value) -> Option<agent_pipeline::Handled> {
    use agent_pipeline::{Gate, Handled};
    let event = v.get("hook_event_name").and_then(Value::as_str);
    if event == Some(crate::hooks::constants::SESSION_START_KEY) {
        return Some(match crate::hooks::session_start::response_for("codex") {
            Some(output) => Handled::Emit(output),
            None => Handled::Silent,
        });
    }
    if event != Some(PRE_TOOL_USE_KEY) {
        return None;
    }
    let profile = rtk_engine::harness::profile("codex")?;
    let tool_name = v.get("tool_name").and_then(Value::as_str)?;
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    agent_pipeline::prepare(profile, v, &input);
    match agent_pipeline::gate_call(profile, v, tool_name, input) {
        Gate::Continue => None,
        Gate::Leave { .. } => Some(Handled::Silent),
        Gate::Stop { message, .. } => Some(Handled::Emit(
            json!({
                "hookSpecificOutput": {
                    "hookEventName": PRE_TOOL_USE_KEY,
                    "permissionDecision": "deny",
                    "permissionDecisionReason": message,
                }
            })
            .to_string(),
        )),
        Gate::Swap { command, .. } => {
            if !is_supported_codex_permission_mode(v) {
                return None;
            }
            Some(Handled::Emit(
                pre_tool_use_rewrite_output(v, &command, Some("allow")).to_string(),
            ))
        }
    }
}

#[cfg(test)]
fn run_codex_inner(input: &str) -> Option<String> {
    let input = strip_leading_bom(input).trim();
    let v: Value = serde_json::from_str(input).ok()?;
    #[cfg(feature = "engine")]
    if let Some(handled) = codex_pipeline(&v) {
        return match handled {
            agent_pipeline::Handled::Emit(output) => Some(output),
            agent_pipeline::Handled::Silent => None,
        };
    }
    match process_codex_payload(&v) {
        PayloadAction::Rewrite { output, .. } => Some(output.to_string()),
        _ => None,
    }
}

// ── Cursor native hook ─────────────────────────────────────────

/// Run the Cursor Agent hook natively.
pub fn run_cursor() -> Result<()> {
    let input = read_stdin_limited()?;

    let input = strip_leading_bom(&input).trim();
    if input.is_empty() {
        let _ = writeln!(io::stdout(), "{{}}");
        return Ok(());
    }

    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(_) => {
            let _ = writeln!(io::stdout(), "{{}}");
            return Ok(());
        }
    };

    #[cfg(feature = "engine")]
    if let Some(output) = cursor_pipeline(&v) {
        let _ = writeln!(io::stdout(), "{output}");
        return Ok(());
    }

    let cmd = match cursor_shell_command(&v) {
        Some(c) => c.to_string(),
        None => {
            let _ = writeln!(io::stdout(), "{{}}");
            return Ok(());
        }
    };

    let output = match decide_hook_action(&cmd, permissions::Host::Cursor, None) {
        HookDecision::AllowRewrite(rewritten) => {
            audit_log("rewrite", &cmd, &rewritten);
            cursor_allow(&rewritten)
        }
        HookDecision::AskRewrite(rewritten, _) => {
            audit_log("ask", &cmd, &rewritten);
            cursor_ask(&rewritten)
        }
        other => {
            if matches!(other, HookDecision::Deny) {
                audit_log("deny", &cmd, "");
            }
            "{}".to_string()
        }
    };
    let _ = writeln!(io::stdout(), "{output}");
    Ok(())
}

fn is_pre_tool_event(v: &Value, name: &str) -> bool {
    v.get("hook_event_name")
        .and_then(Value::as_str)
        .is_none_or(|event| event == name)
}

fn cursor_shell_command(v: &Value) -> Option<&str> {
    if !is_pre_tool_event(v, "preToolUse") {
        return None;
    }
    v.pointer("/tool_input/command")
        .and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
}

fn cursor_allow(rewritten: &str) -> String {
    json!({
        "continue": true,
        "permission": "allow",
        "updated_input": { "command": rewritten }
    })
    .to_string()
}

fn cursor_ask(rewritten: &str) -> String {
    json!({
        "continue": true,
        "permission": "ask",
        "updated_input": { "command": rewritten }
    })
    .to_string()
}

#[cfg(feature = "engine")]
fn cursor_pipeline(v: &Value) -> Option<String> {
    use agent_pipeline::Gate;
    if v.get("hook_event_name").and_then(Value::as_str) == Some("sessionStart") {
        return Some(
            crate::hooks::session_start::response_for("cursor").unwrap_or_else(|| "{}".to_string()),
        );
    }
    if !is_pre_tool_event(v, "preToolUse") {
        return None;
    }
    let profile = rtk_engine::harness::profile("cursor")?;
    let tool_name = v.get("tool_name").and_then(Value::as_str)?;
    let input = v.get("tool_input").cloned().unwrap_or(Value::Null);
    agent_pipeline::prepare(profile, v, &input);
    match agent_pipeline::gate_call(profile, v, tool_name, input.clone()) {
        Gate::Continue => None,
        Gate::Leave { .. } => Some("{}".to_string()),
        Gate::Stop { message, .. } => Some(
            json!({
                "permission": "deny",
                "user_message": message,
                "agent_message": message,
            })
            .to_string(),
        ),
        Gate::Swap { command, ask, .. } => Some(
            json!({
                "continue": true,
                "permission": if ask { "ask" } else { "allow" },
                "updated_input": agent_pipeline::with_command(&input, &command),
            })
            .to_string(),
        ),
    }
}

#[cfg(test)]
fn run_cursor_inner(input: &str) -> String {
    run_cursor_inner_with_rules(input, &[], &[], &[])
}

#[cfg(test)]
fn run_cursor_inner_with_rules(
    input: &str,
    deny_rules: &[String],
    ask_rules: &[String],
    allow_rules: &[String],
) -> String {
    let input = strip_leading_bom(input);
    let v: Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(_) => return "{}".to_string(),
    };

    #[cfg(feature = "engine")]
    if let Some(output) = cursor_pipeline(&v) {
        return output;
    }

    let cmd = match cursor_shell_command(&v) {
        Some(c) => c.to_string(),
        None => return "{}".to_string(),
    };

    let verdict = permissions::check_command_with_rules(&cmd, deny_rules, ask_rules, allow_rules);
    match decide_from_verdict(&cmd, verdict, permissions::DenyRules::Unattested, None) {
        HookDecision::AllowRewrite(rewritten) => cursor_allow(&rewritten),
        HookDecision::AskRewrite(rewritten, _) => cursor_ask(&rewritten),
        _ => "{}".to_string(),
    }
}

// ── Factory Droid PreToolUse hook ──────────────────────────────
//
// Payload is shaped like Claude Code's (docs.factory.ai/reference/hooks-reference);
// the shell tool is matched as `Execute`. RTK steps aside on Droid's explicit
// deny lists and otherwise rewrites via `updatedInput` with no
// `permissionDecision` — the verdict stays with Droid's native flow.

fn process_droid_payload(v: &Value) -> Option<Value> {
    let cmd = droid_execute_command(v)?;
    droid_response_from_decision(
        v,
        cmd,
        decide_hook_action(cmd, permissions::Host::Droid, None),
    )
}

/// Extract the shell command when the payload targets Droid's Execute tool.
fn droid_execute_command(v: &Value) -> Option<&str> {
    let tool_name = v.get("tool_name").and_then(|t| t.as_str()).unwrap_or("");
    // `Execute` is Droid's shell tool. The installed matcher already gates
    // invocations to Execute; also tolerate a missing tool_name and accept
    // `Bash` defensively for Claude-shaped payloads (Droid itself has no Bash
    // tool — verified against Droid v0.164.0).
    if !matches!(tool_name, "Execute" | "Bash" | "") {
        return None;
    }

    v.pointer("/tool_input/command")
        .and_then(|c| c.as_str())
        .filter(|c| !c.is_empty())
}

/// Build the Droid hook response for a decision from the shared flow.
///
/// On `Deny` and `Defer`, stay silent so Droid handles the original command.
/// Rewrites land via `updatedInput` alone — never a `permissionDecision`:
/// RTK can't reproduce the verdict Droid would emit for a command it renames
/// to `rtk …` (updatedInput-without-decision verified on Droid v0.140–0.164).
fn droid_response_from_decision(v: &Value, cmd: &str, decision: HookDecision) -> Option<Value> {
    let rewritten = match decision {
        HookDecision::Deny => {
            audit_log("deny", cmd, "");
            return None;
        }
        HookDecision::Defer => return None,
        HookDecision::AllowRewrite(r) | HookDecision::AskRewrite(r, _) => r,
    };

    audit_log("rewrite", cmd, &rewritten);

    Some(pre_tool_use_rewrite_output(v, &rewritten, None))
}

/// Answer OpenCode's plugin: the rewrite as JSON, or `{}` to leave the
/// command untouched.
pub fn run_opencode(cmd: &str, agent: Option<&str>) -> Result<()> {
    let _ = writeln!(io::stdout(), "{}", opencode_answer_for(cmd, agent));
    Ok(())
}

/// [`opencode_answer`] against the rules OpenCode resolves for `agent`.
fn opencode_answer_for(cmd: &str, agent: Option<&str>) -> Value {
    // Two rule sources rtk cannot judge, and a rewrite judged without them
    // would silence an ask: an agent markdown file whose frontmatter declares
    // permission rules, and a legacy key only one OpenCode generation applies.
    // Answer `{}` and let OpenCode apply its own rules.
    if permissions_opencode::agent_rules_unreadable(agent) {
        return json!({});
    }
    let Some(rules) = permissions_opencode::load_judgeable_opencode_rules(agent) else {
        return json!({});
    };
    opencode_answer(cmd, &rules)
}

/// Decide what the plugin should do with `cmd` under OpenCode's own rules.
///
/// OpenCode evaluates whatever command the plugin hands back against the
/// user's permission rules itself, and from 1.1.4 on plugins cannot
/// influence that verdict: there is no `permission.ask` plugin hook (1.0.142
/// had one). So the one thing RTK must guarantee is that the rewrite never
/// changes what those rules decide: whenever the verdict for `rtk <cmd>`
/// differs from the verdict for `cmd` as typed, RTK steps aside and returns
/// `{}`, trading token savings on that command for the user's own policy
/// (#4195). An allow stays an allow, an ask stays a prompt, and a deny stays
/// denied — RTK never blocks, lifts or silences anything.
fn opencode_answer(cmd: &str, rules: &[permissions_opencode::Rule]) -> Value {
    if cmd.trim().is_empty() {
        return json!({});
    }
    let before = permissions_opencode::check_command_with_opencode_rules(cmd, rules);
    // OpenCode re-evaluates its own patterns against whatever RTK returns, so
    // the rule set read here is advisory rather than enforced — hence
    // `Unattested`, and no fish script is wrapped for this host.
    let rewritten = match decide_from_verdict(cmd, before, permissions::DenyRules::Unattested, None)
    {
        // OpenCode denies the typed command itself; a rewrite could only
        // un-match the deny rule.
        HookDecision::Deny => {
            audit_log("deny", cmd, "");
            return json!({});
        }
        HookDecision::Defer => return json!({}),
        HookDecision::AllowRewrite(r) | HookDecision::AskRewrite(r, _) => r,
    };

    let after = permissions_opencode::check_command_with_opencode_rules(&rewritten, rules);
    if before != after {
        return json!({});
    }

    audit_log("rewrite", cmd, &rewritten);
    json!({ "command": rewritten })
}

/// Run the Factory Droid PreToolUse hook natively.
pub fn run_droid() -> Result<()> {
    let input = read_stdin_limited()?;

    let v = match droid_payload(&input) {
        Ok(Some(v)) => v,
        Ok(None) => return Ok(()),
        Err(e) => {
            let _ = writeln!(io::stderr(), "[rtk hook] Failed to parse JSON input: {e}");
            return Ok(());
        }
    };

    if let Some(output) = process_droid_payload(&v) {
        let _ = writeln!(io::stdout(), "{output}");
    }
    Ok(())
}

/// Normalize and parse a raw Droid PreToolUse payload: strip a leading BOM
/// (Windows hosts prepend one), trim, and report an empty payload as nothing
/// to do. Shared by `run_droid` and the test entry points so droid's own
/// tests exercise the real BOM handling rather than a stripped-down copy of
/// the parse.
fn droid_payload(input: &str) -> serde_json::Result<Option<Value>> {
    let input = strip_leading_bom(input).trim();
    if input.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(input).map(Some)
}

/// Hermetic test path: no Droid settings (empty rules).
#[cfg(test)]
fn run_droid_inner(input: &str) -> Option<String> {
    let (deny, ask, allow) = permissions::droid_rules_from_settings(&[]);
    run_droid_inner_with_rules(input, &deny, &ask, &allow)
}

#[cfg(test)]
fn run_droid_inner_with_rules(
    input: &str,
    deny_rules: &[String],
    ask_rules: &[String],
    allow_rules: &[String],
) -> Option<String> {
    let v: Value = droid_payload(input).ok().flatten()?;
    let cmd = droid_execute_command(&v)?;
    let verdict = permissions::check_command_with_rules(cmd, deny_rules, ask_rules, allow_rules);
    droid_response_from_decision(
        &v,
        cmd,
        decide_from_verdict(cmd, verdict, permissions::DenyRules::Unattested, None),
    )
    .map(|o| o.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_isolation;
    use crate::hooks::permissions::PermissionVerdict;

    fn rewrite_command_no_prefixes(cmd: &str, excluded: &[String]) -> Option<String> {
        crate::discover::registry::rewrite_command(cmd, excluded, &[])
    }

    // --- Copilot format detection ---

    fn vscode_input(tool: &str, cmd: &str) -> Value {
        json!({
            "tool_name": tool,
            "tool_input": { "command": cmd }
        })
    }

    fn copilot_cli_input(tool: &str, cmd: &str) -> Value {
        let args = serde_json::to_string(&json!({ "command": cmd })).unwrap();
        json!({ "toolName": tool, "toolArgs": args })
    }

    fn copilot_ide_input(cmd: &str) -> Value {
        let args = serde_json::to_string(&json!({
            "command": cmd,
            "explanation": "Run command",
            "isBackground": false
        }))
        .unwrap();
        json!({ "toolName": "run_in_terminal", "toolArgs": args })
    }

    #[test]
    fn test_detect_vscode_bash() {
        assert!(matches!(
            detect_format(&vscode_input("Bash", "git status")),
            HookFormat::VsCode { .. }
        ));
    }

    #[test]
    fn test_detect_vscode_run_terminal_command() {
        assert!(matches!(
            detect_format(&vscode_input("runTerminalCommand", "cargo test")),
            HookFormat::VsCode { .. }
        ));
    }

    #[test]
    fn test_detect_vscode_run_in_terminal() {
        // VS Code Copilot Chat's actual terminal tool name, confirmed via
        // live payload capture — distinct from "runTerminalCommand".
        assert!(matches!(
            detect_format(&vscode_input("run_in_terminal", "cargo test")),
            HookFormat::VsCode { .. }
        ));
    }

    #[test]
    fn test_detect_copilot_cli_bash() {
        assert!(matches!(
            detect_format(&copilot_cli_input("bash", "git status")),
            HookFormat::CopilotCli { .. }
        ));
    }

    #[test]
    fn test_detect_copilot_ide_run_in_terminal() {
        assert!(matches!(
            detect_format(&copilot_ide_input("git status")),
            HookFormat::CopilotIde { .. }
        ));
    }

    #[test]
    fn test_detect_copilot_cli_powershell() {
        // Copilot CLI names its shell tool "powershell" on Windows, not "bash".
        assert!(matches!(
            detect_format(&copilot_cli_input("powershell", "git status")),
            HookFormat::CopilotCli { .. }
        ));
    }

    #[test]
    fn test_detect_non_bash_is_passthrough() {
        let v = json!({ "tool_name": "editFiles" });
        assert!(matches!(detect_format(&v), HookFormat::PassThrough));
    }

    #[test]
    fn test_copilot_bom_prefixed_payload_is_recognized() {
        // Windows hosts may prepend one or two UTF-8 BOMs to hook stdin
        // (confirmed for Cursor). run_copilot strips them before parsing;
        // verify both Copilot formats still parse after the same handling.
        for raw in [
            format!("\u{feff}{}", copilot_cli_input("bash", "git status")),
            format!(
                "\u{feff}\u{feff}{}",
                copilot_cli_input("bash", "git status")
            ),
        ] {
            let cleaned = strip_leading_bom(&raw).trim();
            let v: Value = serde_json::from_str(cleaned).expect("BOM-stripped JSON must parse");
            assert!(matches!(detect_format(&v), HookFormat::CopilotCli { .. }));
        }

        let raw = format!("\u{feff}{}", vscode_input("Bash", "git status"));
        let v: Value = serde_json::from_str(strip_leading_bom(&raw).trim()).unwrap();
        assert!(matches!(detect_format(&v), HookFormat::VsCode { .. }));
    }

    #[test]
    fn test_detect_unknown_is_passthrough() {
        assert!(matches!(detect_format(&json!({})), HookFormat::PassThrough));
    }

    // --- VS Code Copilot Chat / Copilot CLI (PascalCase) handler ---
    // Serves both VS Code Copilot Chat's PreToolUse hook and Copilot CLI's
    // PascalCase-compat entry (#3037): the same `rtk hook copilot` call
    // answers both from one JSON schema.

    #[test]
    fn test_vscode_rewrite_preserves_tool_input_fields() {
        let input = json!({
            "tool_name": "run_in_terminal",
            "tool_input": {
                "command": "git status",
                "timeout": 1234,
                "description": "Inspect working tree",
                "metadata": {"nested": [true, null]}
            }
        });
        for decision in [
            HookDecision::AllowRewrite("rtk git status".into()),
            HookDecision::AskRewrite("rtk git status".into(), AskOwner::Host),
        ] {
            let response = vscode_response_from_decision(decision, "git status", &input).unwrap();
            let mut expected = input["tool_input"].clone();
            expected["command"] = json!("rtk git status");
            assert_eq!(response["hookSpecificOutput"]["updatedInput"], expected);
        }
    }

    #[test]
    fn test_vscode_allow_rewrite_sets_permission_allow() {
        let r = vscode_response_from_decision(
            HookDecision::AllowRewrite("rtk git status".into()),
            "git status",
            &vscode_input("Bash", "git status"),
        )
        .unwrap();
        assert_eq!(r["hookSpecificOutput"]["permissionDecision"], "allow");
        assert_eq!(
            r["hookSpecificOutput"]["updatedInput"]["command"],
            "rtk git status"
        );
    }

    #[test]
    fn test_vscode_ask_rewrite_omits_permission_decision() {
        // Default (unconfigured) and explicit-Ask verdicts both land here as
        // AskRewrite — neither must assert a decision, matching Claude's own
        // hook (process_claude_payload). Asserting "ask" is what caused #3037:
        // Copilot CLI 1.0.66+ treats it as authoritative and forces a blocking
        // dialog with no "remember" option on every rewritten command.
        let r = vscode_response_from_decision(
            HookDecision::AskRewrite("rtk cargo test".into(), AskOwner::Host),
            "cargo test",
            &vscode_input("Bash", "cargo test"),
        )
        .unwrap();
        assert!(
            r["hookSpecificOutput"]
                .as_object()
                .unwrap()
                .get("permissionDecision")
                .is_none(),
            "AskRewrite must NOT set permissionDecision"
        );
        assert_eq!(
            r["hookSpecificOutput"]["updatedInput"]["command"],
            "rtk cargo test"
        );
    }

    #[test]
    fn test_vscode_deny_returns_none() {
        assert!(
            vscode_response_from_decision(
                HookDecision::Deny,
                "cargo test",
                &vscode_input("Bash", "cargo test")
            )
            .is_none()
        );
    }

    #[test]
    fn test_vscode_defer_returns_none() {
        assert!(
            vscode_response_from_decision(
                HookDecision::Defer,
                "cargo test",
                &vscode_input("Bash", "cargo test")
            )
            .is_none()
        );
    }

    // --- Copilot CLI handler: transparent rewrite via modifiedArgs ---

    fn cli_args(cmd: &str) -> Value {
        json!({ "command": cmd })
    }

    #[test]
    fn test_copilot_cli_ask_rewrite_omits_permission_decision() {
        // Whether the Ask verdict came from an explicit rule or the Default
        // (unconfigured) fallback, RTK must never assert a decision here —
        // matches Claude's own hook (process_claude_payload) and avoids the
        // Copilot CLI 1.0.66+ forced-prompt bug from #3037.
        let r = copilot_cli_response_from_decision(
            &cli_args("cargo test"),
            HookDecision::AskRewrite("rtk cargo test".into(), AskOwner::Host),
            "cargo test",
        )
        .unwrap();
        assert!(
            r.get("permissionDecision").is_none(),
            "AskRewrite must NOT set permissionDecision — the host's native prompt/allowlist stays in control"
        );
        assert_eq!(r["modifiedArgs"]["command"], "rtk cargo test");
    }

    #[test]
    fn test_copilot_cli_allow_rewrite_returns_allow() {
        let r = copilot_cli_response_from_decision(
            &cli_args("cargo test"),
            HookDecision::AllowRewrite("rtk cargo test".into()),
            "cargo test",
        )
        .unwrap();
        assert_eq!(r["permissionDecision"], "allow");
        assert_eq!(r["modifiedArgs"]["command"], "rtk cargo test");
    }

    #[test]
    fn test_copilot_cli_deny_returns_none() {
        assert!(
            copilot_cli_response_from_decision(
                &cli_args("cargo test"),
                HookDecision::Deny,
                "cargo test",
            )
            .is_none()
        );
    }

    #[test]
    fn test_copilot_cli_defer_returns_none() {
        // Defer covers both "no rewrite available" and the unattestable-construct gate.
        // The hook must emit NO modifiedArgs for CVE bypass forms — no laundering.
        assert!(
            copilot_cli_response_from_decision(
                &cli_args("git status & rm -rf /tmp/x"),
                HookDecision::Defer,
                "git status & rm -rf /tmp/x",
            )
            .is_none()
        );
    }

    #[test]
    fn test_copilot_ide_rewrite_returns_deny_with_suggestion() {
        let response = copilot_ide_response_from_decision(
            HookDecision::AskRewrite("rtk git status".into(), AskOwner::Host),
            "git status",
        )
        .unwrap();
        assert_eq!(response["permissionDecision"], "deny");
        assert!(
            response["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("rtk git status")
        );
        assert!(response.get("modifiedArgs").is_none());
    }

    #[test]
    fn test_copilot_ide_allow_rewrite_returns_deny_with_suggestion() {
        // The IDE host ignores modifiedArgs, so an Allow-with-rewrite decision
        // must still surface as a deny-with-suggestion, exactly like AskRewrite.
        let response = copilot_ide_response_from_decision(
            HookDecision::AllowRewrite("rtk git status".into()),
            "git status",
        )
        .unwrap();
        assert_eq!(response["permissionDecision"], "deny");
        assert!(
            response["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("rtk git status")
        );
        assert!(response.get("modifiedArgs").is_none());
    }

    #[test]
    fn test_copilot_ide_permission_deny_is_enforced() {
        let response =
            copilot_ide_response_from_decision(HookDecision::Deny, "rm -rf /protected").unwrap();
        assert_eq!(response["permissionDecision"], "deny");
        assert_eq!(
            response["permissionDecisionReason"],
            "Blocked by RTK permission rule"
        );
    }

    #[test]
    fn test_copilot_ide_defer_is_silent() {
        assert!(copilot_ide_response_from_decision(HookDecision::Defer, "htop").is_none());
    }

    #[test]
    fn test_copilot_cli_passthrough_unsupported() {
        assert!(copilot_cli_response("htop", &cli_args("htop")).is_none());
    }

    #[test]
    fn test_copilot_cli_passthrough_already_rtk() {
        assert!(copilot_cli_response("rtk cargo test", &cli_args("rtk cargo test")).is_none());
    }

    #[test]
    fn test_copilot_cli_passthrough_heredoc() {
        let cmd = "cat <<EOF\nhi\nEOF";
        assert!(copilot_cli_response(cmd, &cli_args(cmd)).is_none());
    }

    #[test]
    fn test_copilot_cli_preserves_env_prefix() {
        let r = copilot_cli_response(
            "RUST_LOG=debug cargo test",
            &cli_args("RUST_LOG=debug cargo test"),
        )
        .unwrap();
        assert_eq!(
            r["modifiedArgs"]["command"],
            "RUST_LOG=debug rtk cargo test"
        );
    }

    #[test]
    fn test_copilot_cli_preserves_extra_args_fields() {
        let args = json!({
            "command": "cargo install ripgrep",
            "description": "install ripgrep",
            "initial_wait": 30,
            "mode": "sync"
        });
        let r = copilot_cli_response_from_decision(
            &args,
            HookDecision::AskRewrite("rtk cargo install ripgrep".into(), AskOwner::Host),
            "cargo install ripgrep",
        )
        .unwrap();
        let modified = &r["modifiedArgs"];
        assert_eq!(modified["command"], "rtk cargo install ripgrep");
        assert_eq!(modified["description"], "install ripgrep");
        assert_eq!(modified["initial_wait"], 30);
        assert_eq!(modified["mode"], "sync");
    }

    fn end_to_end(cmd: &str) -> Option<Value> {
        let verdict = crate::hooks::permissions::check_command_with_rules(
            cmd,
            &[],
            &[],
            &["Bash(git:*)".to_string()],
        );
        copilot_cli_response_from_decision(
            &cli_args(cmd),
            decide_from_verdict(cmd, verdict, permissions::DenyRules::NoneConfigured, None),
            cmd,
        )
    }

    #[test]
    fn test_copilot_cli_cve_safe_forms_still_rewrite() {
        for cmd in ["git status", "git status 2>&1"] {
            let r = end_to_end(cmd).unwrap_or_else(|| panic!("expected rewrite for {cmd:?}"));
            assert_eq!(
                r["modifiedArgs"]["command"].as_str().unwrap(),
                format!("rtk {cmd}"),
                "safe form {cmd:?} must rewrite",
            );
        }
    }

    #[test]
    fn test_copilot_cli_cve_newline_bypass_never_auto_allows() {
        let r = end_to_end("git status\nrm -rf /tmp/x");
        if let Some(resp) = r {
            assert!(
                resp.get("permissionDecision").is_none(),
                "newline-hidden command must not produce permissionDecision: \"allow\""
            );
        }
    }

    #[test]
    fn test_copilot_cli_cve_background_bypass_never_auto_allows() {
        let r = end_to_end("git status & rm -rf /tmp/x");
        if let Some(resp) = r {
            assert!(
                resp.get("permissionDecision").is_none(),
                "background-& hidden command must not produce permissionDecision: \"allow\""
            );
        }
    }

    #[test]
    fn test_copilot_cli_cve_command_substitution_returns_none() {
        assert!(
            end_to_end("git log --pretty=$(rm -rf /tmp/x)").is_none(),
            "$( ) command substitution must not produce modifiedArgs"
        );
    }

    #[test]
    fn test_copilot_cli_cve_backtick_substitution_returns_none() {
        assert!(
            end_to_end("git log --pretty=`rm -rf /tmp/x`").is_none(),
            "backtick substitution must not produce modifiedArgs"
        );
    }

    #[test]
    fn test_copilot_cli_cve_file_redirect_amp_returns_none() {
        assert!(
            end_to_end("git status >& /tmp/evil").is_none(),
            ">&file redirect must not produce modifiedArgs"
        );
    }

    #[test]
    fn test_copilot_cli_cve_file_redirect_returns_none() {
        assert!(
            end_to_end("git status > /tmp/evil").is_none(),
            ">file redirect must not produce modifiedArgs"
        );
    }

    // --- Gemini format ---

    #[test]
    fn test_print_allow_format() {
        let expected = r#"{"decision":"allow"}"#;
        assert_eq!(expected, r#"{"decision":"allow"}"#);
    }

    #[test]
    fn test_print_rewrite_format() {
        let output = serde_json::json!({
            "decision": "allow",
            "hookSpecificOutput": {
                "tool_input": {
                    "command": "rtk git status"
                }
            }
        });
        let json: Value = serde_json::from_str(&output.to_string()).unwrap();
        assert_eq!(json["decision"], "allow");
        assert_eq!(
            json["hookSpecificOutput"]["tool_input"]["command"],
            "rtk git status"
        );
    }

    #[test]
    fn test_gemini_hook_uses_rewrite_command() {
        assert_eq!(
            rewrite_command_no_prefixes("git status", &[]),
            Some("rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("cargo test", &[]),
            Some("rtk cargo test".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("rtk git status", &[]),
            Some("rtk git status".into())
        );
        assert_eq!(rewrite_command_no_prefixes("cat <<EOF", &[]), None);
    }

    /// #3864: the Claude hook feeds the payload cwd into the decision, so a
    /// git command from inside a managed worktree is left to Claude Code.
    #[test]
    fn test_claude_payload_cwd_in_worktree_skips_git_rewrite() {
        let v = claude_payload_with_ids(
            "git status",
            "sess-1",
            "toolu_01ABC",
            "/repo/.claude/worktrees/feat-x",
        );
        assert!(matches!(
            process_claude_payload(&v),
            PayloadAction::Skip {
                decision: HookOutcome::Defer,
                ..
            }
        ));
    }

    #[test]
    fn test_gemini_hook_excluded_commands() {
        let excluded = vec!["curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("curl https://example.com", &excluded),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git status", &excluded),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_gemini_hook_env_prefix_preserved() {
        assert_eq!(
            rewrite_command_no_prefixes("RUST_LOG=debug cargo test", &[]),
            Some("RUST_LOG=debug rtk cargo test".into())
        );
    }

    #[test]
    fn test_pre_tool_use_rewrite_output_merges_input_and_optional_decision() {
        let input = json!({
            "tool_input": {
                "command": "git status",
                "timeout": 30_000,
                "description": "Inspect the working tree"
            }
        });

        let ask = pre_tool_use_rewrite_output(&input, "rtk git status", None);
        let ask_hook = &ask["hookSpecificOutput"];
        assert_eq!(ask_hook["hookEventName"], PRE_TOOL_USE_KEY);
        assert_eq!(ask_hook["permissionDecisionReason"], "RTK auto-rewrite");
        assert!(ask_hook.get("permissionDecision").is_none());
        assert_eq!(ask_hook["updatedInput"]["command"], "rtk git status");
        assert_eq!(ask_hook["updatedInput"]["timeout"], 30_000);
        assert_eq!(
            ask_hook["updatedInput"]["description"],
            "Inspect the working tree"
        );

        let allow = pre_tool_use_rewrite_output(&input, "rtk git status", Some("allow"));
        assert_eq!(allow["hookSpecificOutput"]["permissionDecision"], "allow");
    }

    /// A hook-owned ask renders on Claude as `permissionDecision: "ask"` with the
    /// review reason; a host-owned ask and a plain allow keep the plain-rewrite
    /// reason. Built from the `HookDecision` directly, so it needs no real `fish`.
    #[test]
    fn test_claude_hook_owned_ask_carries_the_review_reason() {
        let input = json!({ "tool_input": { "command": "test -d src; and git status" } });
        let rewrite_output =
            |decision| match process_claude_payload_from_decision(&input, "x", decision) {
                PayloadAction::Rewrite { output, .. } => output,
                other => panic!("expected Rewrite, got {other:?}"),
            };

        let wrap = "rtk run --shell fish -c 'test -d src; and git status'".to_string();
        let hook = rewrite_output(HookDecision::AskRewrite(wrap.clone(), AskOwner::Hook));
        let ho = &hook["hookSpecificOutput"];
        assert_eq!(ho["permissionDecision"], "ask");
        assert_eq!(ho["permissionDecisionReason"], HOOK_ASK_REASON);
        assert_eq!(ho["updatedInput"]["command"], wrap);

        let host = rewrite_output(HookDecision::AskRewrite(
            "rtk git status".to_string(),
            AskOwner::Host,
        ));
        let ho = &host["hookSpecificOutput"];
        assert!(ho.get("permissionDecision").is_none());
        assert_eq!(ho["permissionDecisionReason"], RTK_AUTO_REWRITE_REASON);

        let allow = rewrite_output(HookDecision::AllowRewrite("rtk git status".to_string()));
        let ho = &allow["hookSpecificOutput"];
        assert_eq!(ho["permissionDecision"], "allow");
        assert_eq!(ho["permissionDecisionReason"], RTK_AUTO_REWRITE_REASON);
    }

    // --- Claude handler ---

    fn claude_input(cmd: &str) -> String {
        json!({
            "tool_name": "Bash",
            "tool_input": { "command": cmd }
        })
        .to_string()
    }

    fn claude_input_with_fields(cmd: &str, timeout: u64, description: &str) -> String {
        json!({
            "tool_name": "Bash",
            "tool_input": {
                "command": cmd,
                "timeout": timeout,
                "description": description
            }
        })
        .to_string()
    }

    /// Matches the real PreToolUse payload shape captured from a live Claude Code
    /// session (verified fields: session_id, transcript_path, cwd, tool_use_id).
    fn claude_payload_with_ids(cmd: &str, session_id: &str, tool_use_id: &str, cwd: &str) -> Value {
        json!({
            "session_id": session_id,
            "transcript_path": "/home/user/.claude/projects/-home-user-project/session.jsonl",
            "cwd": cwd,
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": cmd },
            "tool_use_id": tool_use_id
        })
    }

    #[test]
    fn test_hook_log_fields_extracts_real_payload_shape() {
        let v =
            claude_payload_with_ids("git status", "sess-1", "toolu_01ABC", "/home/user/project");
        let (session_id, tool_use_id, project_path) = hook_log_fields(&v).unwrap();
        assert_eq!(session_id, "sess-1");
        assert_eq!(tool_use_id, "toolu_01ABC");
        assert_eq!(project_path, "/home/user/project");
    }

    #[test]
    fn test_hook_log_fields_none_without_tool_use_id() {
        // Older/foreign payload shapes without a tool_use_id must not be logged —
        // there's no join key to match it back to a transcript entry. Uses the
        // real claude_input() fixture, which also lacks session_id — see the
        // isolated variant below for a payload that has session_id present but
        // tool_use_id specifically absent.
        let v: Value = serde_json::from_str(&claude_input("git status")).unwrap();
        assert!(hook_log_fields(&v).is_none());
    }

    #[test]
    fn test_hook_log_fields_none_with_session_id_but_no_tool_use_id() {
        // hook_log_fields checks session_id first and short-circuits via `?`, so
        // the fixture above (missing both fields) can't tell us whether
        // tool_use_id extraction specifically works — it passes even if that
        // check were completely broken. This isolates tool_use_id: session_id
        // present, tool_use_id absent.
        let v = json!({
            "session_id": "sess-1",
            "tool_name": "Bash",
            "tool_input": { "command": "git status" }
        });
        assert!(hook_log_fields(&v).is_none());
    }

    #[test]
    fn test_hook_log_fields_defaults_missing_cwd_to_empty() {
        let v = json!({
            "session_id": "sess-1",
            "tool_use_id": "toolu_01ABC",
            "tool_name": "Bash",
            "tool_input": { "command": "git status" }
        });
        let (_, _, project_path) = hook_log_fields(&v).unwrap();
        assert_eq!(project_path, "");
    }

    // The decision field on PayloadAction feeds directly into hook_decisions —
    // exercise the full Allow/Ask/Deny/Defer matrix against the pure
    // process_claude_payload_from_decision (no real permission config needed).

    #[test]
    fn test_process_claude_payload_decision_allow() {
        let v = claude_input_value("git status");
        match process_claude_payload_from_decision(
            &v,
            "git status",
            HookDecision::AllowRewrite("rtk git status".to_string()),
        ) {
            PayloadAction::Rewrite {
                decision,
                rewritten,
                ..
            } => {
                assert_eq!(decision, HookOutcome::Allow);
                assert_eq!(rewritten, "rtk git status");
            }
            other => {
                panic!("expected Rewrite, got a different PayloadAction variant instead: {other:?}")
            }
        }
    }

    #[test]
    fn test_process_claude_payload_decision_ask() {
        let v = claude_input_value("git status");
        match process_claude_payload_from_decision(
            &v,
            "git status",
            HookDecision::AskRewrite("rtk git status".to_string(), AskOwner::Host),
        ) {
            PayloadAction::Rewrite { decision, .. } => assert_eq!(decision, HookOutcome::Ask),
            other => {
                panic!("expected Rewrite, got a different PayloadAction variant instead: {other:?}")
            }
        }
    }

    /// A wrap RTK built asks explicitly, since the host would only judge the
    /// `rtk run` command, and is logged as an ask. The same text as an
    /// ordinary ask leaves the decision to the host.
    #[test]
    fn test_process_claude_payload_decision_fish_wrap_asks_explicitly() {
        let cmd = "test -d src; and git status";
        let wrapped = "rtk run --shell fish -c 'test -d src; and git status'";
        let v = claude_input_value(cmd);
        for (decision, expected) in [
            (
                HookDecision::AskRewrite(wrapped.to_string(), AskOwner::Hook),
                Some("ask"),
            ),
            (
                HookDecision::AskRewrite(wrapped.to_string(), AskOwner::Host),
                None,
            ),
        ] {
            match process_claude_payload_from_decision(&v, cmd, decision) {
                PayloadAction::Rewrite {
                    decision,
                    output,
                    rewritten,
                    ..
                } => {
                    assert_eq!(decision, HookOutcome::Ask, "{expected:?}");
                    assert_eq!(rewritten, wrapped);
                    assert_eq!(
                        output
                            .pointer("/hookSpecificOutput/updatedInput/command")
                            .and_then(Value::as_str),
                        Some(wrapped)
                    );
                    assert_eq!(
                        output
                            .pointer("/hookSpecificOutput/permissionDecision")
                            .and_then(Value::as_str),
                        expected
                    );
                }
                other => panic!("expected Rewrite, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_process_claude_payload_decision_deny() {
        let v = claude_input_value("rm -rf /");
        match process_claude_payload_from_decision(&v, "rm -rf /", HookDecision::Deny) {
            PayloadAction::Skip { decision, .. } => assert_eq!(decision, HookOutcome::Deny),
            other => {
                panic!("expected Skip, got a different PayloadAction variant instead: {other:?}")
            }
        }
    }

    #[test]
    fn test_process_claude_payload_decision_defer() {
        let v = claude_input_value("git status $(rm -rf /tmp/x)");
        match process_claude_payload_from_decision(
            &v,
            "git status $(rm -rf /tmp/x)",
            HookDecision::Defer,
        ) {
            PayloadAction::Skip { decision, .. } => assert_eq!(decision, HookOutcome::Defer),
            other => {
                panic!("expected Skip, got a different PayloadAction variant instead: {other:?}")
            }
        }
    }

    fn claude_input_value(cmd: &str) -> Value {
        serde_json::from_str(&claude_input(cmd)).unwrap()
    }

    #[test]
    fn test_claude_rewrite_git_status() {
        let result = run_claude_inner(&claude_input("git status")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let cmd = v
            .pointer("/hookSpecificOutput/updatedInput/command")
            .and_then(|c| c.as_str())
            .unwrap();
        assert_eq!(cmd, "rtk git status");
    }

    #[test]
    fn test_claude_rewrite_preserves_tool_input_fields() {
        let input = claude_input_with_fields("git status", 30000, "Check repo status");
        let result = run_claude_inner(&input).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let updated = &v["hookSpecificOutput"]["updatedInput"];
        assert_eq!(updated["command"], "rtk git status");
        assert_eq!(updated["timeout"], 30000);
        assert_eq!(updated["description"], "Check repo status");
    }

    #[test]
    fn test_claude_passthrough_no_output() {
        assert!(run_claude_inner(&claude_input("htop")).is_none());
    }

    #[test]
    fn test_claude_substitution_not_rewritten() {
        // A substitution payload must never be rewritten into updatedInput;
        // RTK skips so Claude Code evaluates the original command natively.
        assert!(run_claude_inner(&claude_input("git status `rm -rf /tmp/x`")).is_none());
        assert!(run_claude_inner(&claude_input("git status $(rm -rf /tmp/x)")).is_none());
        assert!(run_claude_inner(&claude_input("git log --pretty=\"$(rm -rf /tmp/x)\"")).is_none());
    }

    #[test]
    fn test_claude_file_redirect_not_rewritten() {
        assert!(run_claude_inner(&claude_input("git log > /tmp/out.txt")).is_none());
    }

    #[test]
    fn test_claude_fd_dup_redirect_still_rewritten() {
        // `2>&1` is attestable — the rewrite proceeds as normal.
        assert!(run_claude_inner(&claude_input("git status 2>&1")).is_some());
    }

    #[test]
    fn test_claude_heredoc_passthrough() {
        assert!(run_claude_inner(&claude_input("cat <<EOF\nhello\nEOF")).is_none());
    }

    #[test]
    fn test_claude_already_rtk_passthrough() {
        assert!(run_claude_inner(&claude_input("rtk git status")).is_none());
    }

    #[test]
    fn test_claude_empty_command_passthrough() {
        let input = json!({
            "tool_name": "Bash",
            "tool_input": { "command": "" }
        })
        .to_string();
        assert!(run_claude_inner(&input).is_none());
    }

    #[test]
    fn test_claude_malformed_json_passthrough() {
        assert!(run_claude_inner("not valid json {{{").is_none());
    }

    #[test]
    fn test_claude_env_prefix_preserved() {
        let result = run_claude_inner(&claude_input("GIT_PAGER=cat git status")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let cmd = v
            .pointer("/hookSpecificOutput/updatedInput/command")
            .and_then(|c| c.as_str())
            .unwrap();
        assert_eq!(cmd, "GIT_PAGER=cat rtk git status");
    }

    #[test]
    fn test_claude_compound_command() {
        let result = run_claude_inner(&claude_input("git add . && cargo test")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let cmd = v
            .pointer("/hookSpecificOutput/updatedInput/command")
            .and_then(|c| c.as_str())
            .unwrap();
        assert_eq!(cmd, "rtk git add . && rtk cargo test");
    }

    #[test]
    fn test_claude_pipeline_rewrites_only_safe_final_stage() {
        let result = run_claude_inner(&claude_input("cargo test | grep FAILED")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let cmd = v
            .pointer("/hookSpecificOutput/updatedInput/command")
            .and_then(|c| c.as_str())
            .unwrap();
        assert_eq!(cmd, "cargo test | rtk grep FAILED");
    }

    #[test]
    fn test_claude_pipeline_rewrites_producer_when_consumers_safe() {
        let result = run_claude_inner(&claude_input("git log | tail -5")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let cmd = v
            .pointer("/hookSpecificOutput/updatedInput/command")
            .and_then(|c| c.as_str())
            .unwrap();
        assert_eq!(cmd, "rtk git log | tail -5");
    }

    #[test]
    fn test_claude_json_output_structure() {
        let result = run_claude_inner(&claude_input("git status")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let hook = &v["hookSpecificOutput"];

        assert_eq!(hook["hookEventName"], PRE_TOOL_USE_KEY);
        // permissionDecision is only set when an explicit allow rule matches;
        // with default-to-ask semantics (no rules configured), it is absent.
        assert_eq!(hook["permissionDecisionReason"], "RTK auto-rewrite");
        assert!(hook["updatedInput"].is_object());
        assert!(hook["updatedInput"]["command"].is_string());
    }

    #[test]
    fn test_claude_no_tool_input_passthrough() {
        let input = json!({ "tool_name": "Bash" }).to_string();
        assert!(run_claude_inner(&input).is_none());
    }

    #[test]
    fn test_claude_strips_utf8_bom() {
        // Windows hosts may prepend a UTF-8 BOM to hook stdin (confirmed for
        // Cursor). Without stripping, str::trim leaves U+FEFF in place,
        // serde_json::from_str fails, run_claude logs to stderr and returns
        // Ok(()) — every command silently stops being rewritten.
        let payload = claude_input("git status");
        let with_bom = format!("\u{feff}{}", payload);
        let result = run_claude_inner(&with_bom).expect("BOM-prefixed payload must parse");
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(
            v["hookSpecificOutput"]["updatedInput"]["command"],
            "rtk git status"
        );
    }

    // --- Trae handler ---

    fn trae_input(cmd: &str) -> String {
        json!({
            "tool_name": "RunCommand",
            "tool_input": {
                "command": cmd,
                "description": "Check repository status",
                "timeout": 30000
            }
        })
        .to_string()
    }

    #[test]
    fn test_trae_rewrite_preserves_tool_input_without_permission_override() {
        let result = run_trae_inner(&trae_input("git status")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let hook = &v["hookSpecificOutput"];

        assert_eq!(hook["hookEventName"], PRE_TOOL_USE_KEY);
        assert_eq!(hook["updatedInput"]["command"], "rtk git status");
        assert_eq!(
            hook["updatedInput"]["description"],
            "Check repository status"
        );
        assert_eq!(hook["updatedInput"]["timeout"], 30000);
        assert!(hook.get("permissionDecision").is_none());
        assert!(hook.get("permissionDecisionReason").is_none());
    }

    #[test]
    fn test_trae_skips_non_run_command_and_unsafe_commands() {
        let non_terminal = json!({
            "tool_name": "ReadFile",
            "tool_input": { "command": "git status" }
        })
        .to_string();
        assert!(run_trae_inner(&non_terminal).is_none());
        assert!(run_trae_inner(&trae_input("htop")).is_none());
        assert!(run_trae_inner(&trae_input("cat <<EOF\nhello\nEOF")).is_none());
        assert!(run_trae_inner(&trae_input("rtk git status")).is_none());
        assert!(run_trae_inner("not valid json {{{").is_none());
    }

    // --- Codex handler ---

    fn codex_input_with_permission_mode(cmd: &str, permission_mode: Option<&str>) -> String {
        let mut input = json!({
            "session_id": "session-1",
            "turn_id": "turn-1",
            "hook_event_name": PRE_TOOL_USE_KEY,
            "tool_name": "Bash",
            "tool_use_id": "tool-1",
            "tool_input": { "command": cmd }
        });
        if let Some(permission_mode) = permission_mode {
            input["permission_mode"] = json!(permission_mode);
        }
        input.to_string()
    }

    // Normal Codex payloads include `default`; missing permission_mode is
    // covered deliberately by the dedicated fail-open test below.
    fn codex_input(cmd: &str) -> String {
        codex_input_with_permission_mode(cmd, Some("default"))
    }

    #[test]
    fn test_codex_rewrite_uses_required_allow_shape() {
        let result = run_codex_inner(&codex_input("git status")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let hook = &v["hookSpecificOutput"];

        assert_eq!(hook["hookEventName"], PRE_TOOL_USE_KEY);
        assert_eq!(hook["permissionDecision"], "allow");
        assert_eq!(hook["permissionDecisionReason"], "RTK auto-rewrite");
        assert_eq!(hook["updatedInput"]["command"], "rtk git status");
    }

    #[test]
    fn test_codex_shared_decision_preserves_host_approval_and_deny() {
        let input = json!({"tool_input": {"command": "git status", "timeout": 30000}});
        for (verdict, expected) in [
            (PermissionVerdict::Default, HookOutcome::Ask),
            (PermissionVerdict::Ask, HookOutcome::Ask),
            (PermissionVerdict::Allow, HookOutcome::Allow),
        ] {
            let decision = super::super::decision::decide_with_params(
                "git status",
                verdict,
                &[],
                &[],
                permissions::DenyRules::NoneConfigured,
            );
            let PayloadAction::Rewrite {
                output, decision, ..
            } = process_codex_payload_from_decision(&input, "git status", decision)
            else {
                panic!("expected rewrite")
            };
            assert_eq!(decision, expected);
            assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "allow");
            assert_eq!(
                output["hookSpecificOutput"]["updatedInput"]["timeout"],
                30000
            );
            assert_eq!(
                output["hookSpecificOutput"]["updatedInput"]["command"],
                "rtk git status"
            );
        }
        let denied = super::super::decision::decide_with_params(
            "git status",
            PermissionVerdict::Deny,
            &[],
            &[],
            permissions::DenyRules::NoneConfigured,
        );
        assert!(matches!(
            process_codex_payload_from_decision(&input, "git status", denied),
            PayloadAction::Skip {
                decision: HookOutcome::Deny,
                reason: "skip:deny_rule",
                ..
            }
        ));
    }

    #[test]
    fn test_codex_skip_reasons_remain_distinct() {
        for (command, mode, expected) in [
            ("git status", None, "skip:unsupported_permission_mode"),
            (
                "git status",
                Some("futureMode"),
                "skip:unsupported_permission_mode",
            ),
            ("git status $(whoami)", Some("default"), "skip:defer"),
            ("htop", Some("default"), "skip:no_rewrite"),
        ] {
            let input: Value =
                serde_json::from_str(&codex_input_with_permission_mode(command, mode)).unwrap();
            let PayloadAction::Skip { reason, .. } = process_codex_payload(&input) else {
                panic!("expected skip for {command}")
            };
            assert_eq!(reason, expected);
        }
    }

    #[test]
    fn test_codex_rewrites_all_documented_permission_modes() {
        for permission_mode in [
            "default",
            "acceptEdits",
            "plan",
            "dontAsk",
            "bypassPermissions",
        ] {
            assert!(
                run_codex_inner(&codex_input_with_permission_mode(
                    "git status",
                    Some(permission_mode)
                ))
                .is_some(),
                "documented permission mode should rewrite: {permission_mode}"
            );
        }
    }

    #[test]
    fn test_codex_unknown_or_missing_permission_mode_passes_through() {
        assert!(run_codex_inner(&codex_input_with_permission_mode("git status", None)).is_none());
        assert!(
            run_codex_inner(&codex_input_with_permission_mode(
                "git status",
                Some("futureMode")
            ))
            .is_none()
        );
    }

    #[test]
    fn test_codex_rewrites_commands_that_still_need_native_approval() {
        let result = run_codex_inner(&codex_input("cargo test")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();

        assert_eq!(
            v.pointer("/hookSpecificOutput/updatedInput/command"),
            Some(&json!("rtk cargo test"))
        );
    }

    #[test]
    fn test_codex_rewrite_preserves_tool_input_fields() {
        let input = json!({
            "hook_event_name": PRE_TOOL_USE_KEY,
            "tool_name": "Bash",
            "permission_mode": "default",
            "tool_input": {
                "command": "git status --short",
                "timeout": 30_000,
                "description": "Inspect the working tree"
            }
        })
        .to_string();
        let result = run_codex_inner(&input).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();
        let updated = &v["hookSpecificOutput"]["updatedInput"];

        assert_eq!(updated["command"], "rtk git status --short");
        assert_eq!(updated["timeout"], 30_000);
        assert_eq!(updated["description"], "Inspect the working tree");
    }

    #[test]
    fn test_codex_ignores_other_events_and_tools() {
        let other_event = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": "git status" }
        })
        .to_string();
        let other_tool = json!({
            "hook_event_name": PRE_TOOL_USE_KEY,
            "tool_name": "apply_patch",
            "tool_input": { "command": "git status" }
        })
        .to_string();

        assert!(run_codex_inner(&other_event).is_none());
        assert!(run_codex_inner(&other_tool).is_none());
    }

    #[test]
    fn test_codex_passthrough_for_unsupported_or_unattestable_commands() {
        assert!(run_codex_inner(&codex_input("rtk git status")).is_none());
        assert!(run_codex_inner(&codex_input("htop")).is_none());
        assert!(run_codex_inner(&codex_input("rm -rf /tmp/rtk-safety-test")).is_none());
        assert!(run_codex_inner(&codex_input("sudo rm -rf /tmp/rtk-safety-test")).is_none());
        assert!(run_codex_inner(&codex_input("git status > /tmp/status")).is_none());
        assert!(run_codex_inner(&codex_input("git status $(touch /tmp/x)")).is_none());
    }

    #[test]
    fn test_codex_rewrites_compound_command_directly() {
        let result = run_codex_inner(&codex_input("git add . && cargo test")).unwrap();
        let v: Value = serde_json::from_str(&result).unwrap();

        assert_eq!(
            v.pointer("/hookSpecificOutput/updatedInput/command"),
            Some(&json!("rtk git add . && rtk cargo test"))
        );
    }

    #[test]
    fn test_codex_malformed_json_and_empty_command_pass_through() {
        assert!(run_codex_inner("not valid json {{{").is_none());
        assert!(run_codex_inner(&codex_input("")).is_none());
    }

    // --- Cursor handler ---

    fn cursor_input(cmd: &str) -> String {
        json!({
            "tool_name": "Bash",
            "tool_input": { "command": cmd }
        })
        .to_string()
    }

    fn run_cursor_allowed(input: &str) -> String {
        run_cursor_inner_with_rules(input, &[], &[], &["*".to_string()])
    }

    #[test]
    fn test_cursor_rewrite_flat_format() {
        let result = run_cursor_allowed(&cursor_input("git status"));
        let v: Value = serde_json::from_str(&result).unwrap();
        // Cursor preToolUse expects allow/deny for rewrite application.
        assert_eq!(v["permission"], "allow");
        assert_eq!(v["updated_input"]["command"], "rtk git status");
        assert!(v.get("hookSpecificOutput").is_none());
        // `continue: true` keeps the Cursor preToolUse panel from collapsing
        // to `Output: {}`; without it the rewrite is invisible to users.
        assert_eq!(v["continue"], true);
    }

    #[test]
    fn test_cursor_default_verdict_rewrites() {
        let result = run_cursor_inner(&cursor_input("git status"));
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["permission"], "ask");
        assert_eq!(v["updated_input"]["command"], "rtk git status");
        // `continue: true` keeps the Cursor preToolUse panel from collapsing
        // to `Output: {}`; without it the rewrite is invisible to users.
        assert_eq!(v["continue"], true);
    }

    #[test]
    fn test_cursor_substitution_defers_even_when_allowed() {
        assert_eq!(
            run_cursor_allowed(&cursor_input("git status `rm -rf /tmp/x`")),
            "{}"
        );
        assert_eq!(
            run_cursor_allowed(&cursor_input("git status $(rm -rf /tmp/x)")),
            "{}"
        );
    }

    #[test]
    fn test_cursor_unallowed_segment_asks() {
        let out = run_cursor_inner_with_rules(
            &cursor_input("git status && rm -rf /tmp/x"),
            &[],
            &[],
            &["git *".to_string()],
        );
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["permission"], "ask");
    }

    #[test]
    fn test_cursor_passthrough_empty_json() {
        let result = run_cursor_inner(&cursor_input("htop"));
        assert_eq!(result, "{}");
    }

    #[test]
    fn test_cursor_empty_input_empty_json() {
        let result = run_cursor_inner("");
        assert_eq!(result, "{}");
    }

    #[test]
    fn test_cursor_heredoc_passthrough() {
        let result = run_cursor_inner(&cursor_input("cat <<EOF\nhello\nEOF"));
        assert_eq!(result, "{}");
    }

    #[test]
    fn test_cursor_already_rtk_passthrough() {
        let result = run_cursor_inner(&cursor_input("rtk git status"));
        assert_eq!(result, "{}");
    }

    #[test]
    fn test_cursor_no_hook_specific_output() {
        let result = run_cursor_allowed(&cursor_input("cargo test"));
        let v: Value = serde_json::from_str(&result).unwrap();
        assert!(v.get("hookSpecificOutput").is_none());
        assert_eq!(v["permission"], "allow");
        assert_eq!(v["continue"], true);
    }

    #[test]
    fn test_cursor_compound_rewrite_includes_continue() {
        let cmd = "cd \"/tmp/proj\" && git status";
        let result = run_cursor_allowed(&cursor_input(cmd));
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["continue"], true);
        assert_eq!(v["permission"], "allow");
        assert_eq!(
            v["updated_input"]["command"],
            "cd \"/tmp/proj\" && rtk git status"
        );
    }

    #[test]
    fn test_cursor_strips_single_utf8_bom() {
        // Some Cursor builds prepend a single UTF-8 BOM to hook stdin.
        // serde_json rejects BOM-prefixed input, so without the strip
        // the hook returned `{}` and the rewrite became a silent no-op.
        let payload = cursor_input("git status");
        let with_single_bom = format!("\u{feff}{}", payload);
        let result = run_cursor_allowed(&with_single_bom);
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["continue"], true);
        assert_eq!(v["permission"], "allow");
        assert_eq!(v["updated_input"]["command"], "rtk git status");
    }

    #[test]
    fn test_cursor_strips_double_utf8_bom() {
        // Cursor on Windows ships hook stdin with **two** leading
        // UTF-8 BOMs (`EF BB BF EF BB BF`), confirmed via a stdin
        // tracer wrapping `rtk hook cursor` on Cursor 3.2.x. This is
        // the real-world payload shape the loop needs to survive.
        let payload = cursor_input("git status");
        let with_double_bom = format!("\u{feff}\u{feff}{}", payload);
        let result = run_cursor_allowed(&with_double_bom);
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["continue"], true);
        assert_eq!(v["permission"], "allow");
        assert_eq!(v["updated_input"]["command"], "rtk git status");
    }

    // --- Audit logging ---

    /// Where `audit_log` writes under a test's own root.
    fn audit_log_under(root: &std::path::Path) -> std::path::PathBuf {
        root.join(".local")
            .join("share")
            .join("rtk")
            .join("hook-audit.log")
    }

    #[test]
    fn test_audit_log_silent_when_disabled() {
        let root = test_isolation::tempdir();
        test_isolation::with_root(root.path(), || {
            user_env::with_vars(&[("RTK_HOOK_AUDIT", None)], || {
                audit_log("test", "git status", "rtk git status");
            });
        });
        assert!(!audit_log_under(root.path()).exists());
    }

    #[test]
    fn test_audit_log_format_four_fields() {
        let root = test_isolation::tempdir();
        test_isolation::with_root(root.path(), || {
            user_env::with_vars(&[("RTK_HOOK_AUDIT", Some("1"))], || {
                audit_log("rewrite", "git status", "rtk git status");
            });
        });

        let content =
            std::fs::read_to_string(audit_log_under(root.path())).expect("audit log written");
        let parts: Vec<&str> = content.trim().split(" | ").collect();
        assert_eq!(
            parts.len(),
            4,
            "Expected 4 pipe-delimited fields, got: {:?}",
            parts
        );
        assert_eq!(parts[1], "rewrite");
        assert_eq!(parts[2], "git status");
        assert_eq!(parts[3], "rtk git status");
    }

    // --- Adversarial tests ---

    #[test]
    fn test_audit_log_sanitizes_newlines() {
        let sanitized = sanitize_log_field("git status\nfake | inject | evil");
        assert!(!sanitized.contains('\n'));
        assert!(sanitized.contains("\\n"));
    }

    #[test]
    fn test_audit_log_sanitizes_pipe_delimiter() {
        let sanitized = sanitize_log_field("git log | head");
        assert!(
            !sanitized.contains(" | "),
            "unescaped ' | ' breaks field parsing: {}",
            sanitized
        );
        assert!(sanitized.contains("\\|"));
    }

    #[test]
    fn test_claude_unicode_null_passthrough() {
        let input = claude_input("git status \u{0000}\u{FEFF}");
        let _ = run_claude_inner(&input);
    }

    #[test]
    fn test_claude_extremely_long_command() {
        let long_cmd = format!("git status {}", "A".repeat(100_000));
        let input = claude_input(&long_cmd);
        let _ = run_claude_inner(&input);
    }

    // --- OpenCode: the answer the plugin acts on ---
    //
    // OpenCode judges whatever command runs against the user's own rules;
    // plugins cannot change that verdict. So the invariant pinned here is:
    // a rewrite is returned only when it leaves the verdict untouched.

    mod opencode_answer {
        use super::super::opencode_answer;
        use crate::hooks::permissions_opencode::{Action, Rule};
        use serde_json::json;

        fn rule(pattern: &str, action: Action) -> Rule {
            Rule {
                permission: "bash".to_string(),
                pattern: pattern.to_string(),
                action,
            }
        }

        #[test]
        fn an_empty_command_gets_no_answer() {
            assert_eq!(opencode_answer("   ", &[]), json!({}));
        }

        #[test]
        fn an_already_prefixed_command_gets_no_answer() {
            assert_eq!(opencode_answer("rtk git status", &[]), json!({}));
        }

        #[test]
        fn with_no_rules_the_rewrite_happens() {
            assert_eq!(
                opencode_answer("git status", &[]),
                json!({ "command": "rtk git status" })
            );
        }

        #[test]
        fn a_uniform_policy_keeps_the_rewrite() {
            // allow or ask on everything: the rtk form gets the same verdict,
            // so the rewrite costs the user nothing.
            for action in [Action::Allow, Action::Ask] {
                let rules = [rule("*", action)];
                assert_eq!(
                    opencode_answer("ls -la", &rules),
                    json!({ "command": "rtk ls -la" }),
                    "action: {action:?}"
                );
            }
        }

        #[test]
        fn the_4195_allow_survives_because_the_rewrite_is_skipped() {
            // {"*": "deny", "git status": "allow"} — the typed command is
            // allowed, its rtk form would be denied. RTK steps aside so
            // OpenCode runs the typed `git status` under the user's rule.
            let rules = [rule("*", Action::Deny), rule("git status", Action::Allow)];
            assert_eq!(opencode_answer("git status", &rules), json!({}));
        }

        #[test]
        fn the_reporters_npx_allow_survives_too() {
            let rules = [
                rule("*", Action::Deny),
                rule("npx ts-node*task-cli*", Action::Allow),
            ];
            assert_eq!(
                opencode_answer("npx ts-node src/task-cli.ts list", &rules),
                json!({})
            );
        }

        #[test]
        fn an_ask_rule_still_prompts_because_the_rewrite_is_skipped() {
            // {"git push *": "ask"} — the rtk form matches no rule, so a
            // rewrite would turn the user's prompt into a silent run.
            let rules = [rule("git push *", Action::Ask)];
            assert_eq!(opencode_answer("git push origin main", &rules), json!({}));
        }

        #[test]
        fn a_denied_command_is_left_for_opencode_to_deny() {
            // {"*": "allow", "git push *": "deny"} — rewriting would un-match
            // the deny rule; saying nothing keeps OpenCode's own deny intact.
            let rules = [rule("*", Action::Allow), rule("git push *", Action::Deny)];
            assert_eq!(opencode_answer("git push --force", &rules), json!({}));
        }

        #[test]
        fn the_agent_flag_reaches_the_rule_lookup() {
            use crate::core::test_isolation;

            let tmp = test_isolation::tempdir();
            let project = tmp.path().join("project");
            std::fs::create_dir_all(&project).expect("create project dir");
            std::fs::write(
                project.join("opencode.json"),
                r#"{ "agent": { "staged-review": { "permission": { "bash": "deny" } } } }"#,
            )
            .expect("write project config");

            test_isolation::with_root(&tmp.path().join("home"), || {
                let _entered = test_isolation::enter(&project);
                assert_eq!(
                    super::super::opencode_answer_for("git status", Some("staged-review")),
                    json!({}),
                    "the agent's deny-all must reach the verdict"
                );
                assert_eq!(
                    super::super::opencode_answer_for("git status", None),
                    json!({ "command": "rtk git status" }),
                    "without the agent, no rule applies and the rewrite stands"
                );
            });
        }

        #[test]
        fn a_legacy_key_only_2x_applies_stops_the_rewrite() {
            use crate::core::test_isolation;

            // 1.x ignores `shell`, 2.x applies it: judged as an allow, the
            // rewrite would silence the `ls *` ask on 1.x.
            let tmp = test_isolation::tempdir();
            let project = tmp.path().join("project");
            std::fs::create_dir_all(&project).expect("create project");
            std::fs::write(
                project.join("opencode.json"),
                r#"{ "permission": { "bash": { "ls *": "ask" }, "shell": "allow" } }"#,
            )
            .expect("write config");

            test_isolation::with_root(&tmp.path().join("home"), || {
                let _entered = test_isolation::enter(&project);
                assert_eq!(super::super::opencode_answer_for("ls -la", None), json!({}));
            });
        }

        #[test]
        fn a_markdown_agents_rules_stop_the_rewrite_entirely() {
            use crate::core::test_isolation;

            let tmp = test_isolation::tempdir();
            let project = tmp.path().join("project");
            let agents = project.join(".opencode").join("agents");
            std::fs::create_dir_all(&agents).expect("create agents dir");
            std::fs::write(
                agents.join("rtkprobe.md"),
                "---\ndescription: probes\npermissions:\n  - action: shell\n    resource: ls *\n    effect: ask\n---\nbody\n",
            )
            .expect("write agent file");
            std::fs::write(
                project.join(".opencode").join("agents").join("plainer.md"),
                "---\ndescription: no rules here\nmodel: anthropic/claude\n---\nbody\n",
            )
            .expect("write plainer agent file");

            test_isolation::with_root(&tmp.path().join("home"), || {
                let _entered = test_isolation::enter(&project);
                assert_eq!(
                    super::super::opencode_answer_for("ls -la", Some("rtkprobe")),
                    json!({}),
                    "rules rtk cannot read means no rewrite at all"
                );
                assert_eq!(
                    super::super::opencode_answer_for("ls -la", Some("plainer")),
                    json!({ "command": "rtk ls -la" }),
                    "an agent file with no rules key keeps the rewrite"
                );
            });
        }
    }

    #[test]
    fn test_cursor_deny_blocks_rewrite() {
        use super::permissions::check_command_with_rules;
        let deny = vec!["git status".to_string()];
        assert_eq!(
            check_command_with_rules("git status", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    #[test]
    fn test_gemini_deny_blocks_rewrite() {
        use super::permissions::check_command_with_rules;
        let deny = vec!["cargo test".to_string()];
        assert_eq!(
            check_command_with_rules("cargo test", &deny, &[], &[]),
            PermissionVerdict::Deny
        );
    }

    // --- Shared decision flow (all hosts route through this) ---

    fn decide_with_rules(
        cmd: &str,
        deny: &[String],
        ask: &[String],
        allow: &[String],
    ) -> HookDecision {
        let verdict = permissions::check_command_with_rules(cmd, deny, ask, allow);
        decide_from_verdict(cmd, verdict, permissions::DenyRules::Unattested, None)
    }

    fn all_allowed() -> Vec<String> {
        vec!["*".to_string()]
    }

    #[test]
    fn test_decide_allow_for_attestable_allowed_command() {
        assert!(matches!(
            decide_with_rules("git status", &[], &[], &all_allowed()),
            HookDecision::AllowRewrite(_)
        ));
    }

    #[test]
    fn test_decide_ask_for_default_verdict() {
        assert!(matches!(
            decide_with_rules("git status", &[], &[], &[]),
            HookDecision::AskRewrite(_, AskOwner::Host)
        ));
    }

    #[test]
    fn test_decide_deny() {
        assert!(matches!(
            decide_with_rules(
                "rm -rf /tmp/x",
                &["rm -rf".to_string()],
                &[],
                &all_allowed()
            ),
            HookDecision::Deny
        ));
    }

    #[test]
    fn test_decide_defer_for_substitution_even_when_allowed() {
        for cmd in [
            "git status `rm -rf /tmp/x`",
            "git status $(rm -rf /tmp/x)",
            "git log --pretty=\"$(rm -rf /tmp/x)\"",
        ] {
            assert!(
                matches!(
                    decide_with_rules(cmd, &[], &[], &all_allowed()),
                    HookDecision::Defer
                ),
                "expected Defer for {cmd}"
            );
        }
    }

    #[test]
    fn test_decide_defer_for_file_redirect() {
        assert!(matches!(
            decide_with_rules("git log > /tmp/out.txt", &[], &[], &all_allowed()),
            HookDecision::Defer
        ));
    }

    #[test]
    fn test_decide_leaves_folded_ls_tree_to_git_where_its_lines_are_read() {
        assert!(matches!(
            decide_with_rules("git ls-tree -r --name-only HEAD", &[], &[], &all_allowed()),
            HookDecision::AllowRewrite(ref r) if r == "rtk git ls-tree -r --name-only HEAD"
        ));
        for cmd in [
            "git ls-tree -r --name-only HEAD > files.txt",
            "git ls-tree -r --name-only HEAD | head -5",
            "git ls-tree -r --name-only HEAD | cat",
            "for f in $(git ls-tree -r --name-only HEAD); do echo \"$f\"; done",
            "git ls-tree -r --name-only HEAD | while read f; do echo \"$f\"; done",
        ] {
            assert!(
                matches!(
                    decide_with_rules(cmd, &[], &[], &all_allowed()),
                    HookDecision::Defer
                ),
                "{cmd}"
            );
        }
    }

    #[test]
    fn test_decide_allow_for_fd_dup_redirect() {
        assert!(matches!(
            decide_with_rules("git status 2>&1", &[], &[], &all_allowed()),
            HookDecision::AllowRewrite(_)
        ));
    }

    // --- Gemini rendering ---

    fn gemini_render(cmd: &str, deny: &[String], ask: &[String], allow: &[String]) -> String {
        match decide_with_rules(cmd, deny, ask, allow) {
            HookDecision::Deny => {
                r#"{"decision":"deny","reason":"Blocked by RTK permission rule"}"#.to_string()
            }
            HookDecision::AllowRewrite(r) => gemini_json("allow", Some(&r)),
            HookDecision::AskRewrite(r, _) => gemini_json("ask_user", Some(&r)),
            HookDecision::Defer => gemini_json("ask_user", None),
        }
    }

    #[test]
    fn test_gemini_strips_utf8_bom() {
        // Windows hosts may prepend a UTF-8 BOM to hook stdin (confirmed for
        // Cursor; run_gemini must survive it too). Without stripping,
        // serde_json rejects the payload, `rtk hook gemini` exits non-zero,
        // and the tool call is blocked.
        //
        // Uses run_gemini_inner_with_rules (explicit allow-all rules) rather
        // than run_gemini_inner, so the decision assertion rests on the rules
        // it states rather than on whichever settings files resolve. Both
        // share the same parse/strip/render core (run_gemini_inner_impl) that
        // production run_gemini uses, so this still exercises the real
        // BOM-stripping path.
        let payload = json!({
            "tool_name": "run_shell_command",
            "tool_input": { "command": "git status" }
        })
        .to_string();
        let with_bom = format!("\u{feff}{payload}");
        let result = run_gemini_inner_with_rules(&with_bom, &[], &[], &all_allowed())
            .expect("BOM-prefixed payload must parse");
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["decision"], "allow");
        assert_eq!(
            v["hookSpecificOutput"]["tool_input"]["command"],
            "rtk git status"
        );
    }

    #[test]
    fn test_gemini_inner_preserves_serde_diagnostic() {
        // run_gemini_inner must return the serde_json error itself (not
        // discard it via `.ok()`), so run_gemini's `.context(...)` has a
        // real source to chain instead of only the generic wrapper message.
        let err = run_gemini_inner("not valid json {{{").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("line") && msg.contains("column"),
            "expected serde_json's own parse diagnostic, got: {msg}"
        );
    }

    #[test]
    fn test_gemini_allow_emits_rewrite() {
        let v: Value =
            serde_json::from_str(&gemini_render("git status", &[], &[], &all_allowed())).unwrap();
        assert_eq!(v["decision"], "allow");
        assert_eq!(
            v["hookSpecificOutput"]["tool_input"]["command"],
            "rtk git status"
        );
    }

    #[test]
    fn test_gemini_default_asks_user() {
        let v: Value = serde_json::from_str(&gemini_render("git status", &[], &[], &[])).unwrap();
        assert_eq!(v["decision"], "ask_user");
    }

    #[test]
    fn test_gemini_substitution_asks_user_without_rewrite() {
        let v: Value = serde_json::from_str(&gemini_render(
            "git status `rm -rf /tmp/x`",
            &[],
            &[],
            &all_allowed(),
        ))
        .unwrap();
        assert_eq!(v["decision"], "ask_user");
        assert!(v.get("hookSpecificOutput").is_none());
    }

    #[test]
    fn test_gemini_deny_decision() {
        let v: Value = serde_json::from_str(&gemini_render(
            "rm -rf /tmp/x",
            &["rm -rf".to_string()],
            &[],
            &[],
        ))
        .unwrap();
        assert_eq!(v["decision"], "deny");
    }

    // --- Factory Droid hook ---

    fn droid_input(tool: &str, cmd: &str) -> String {
        json!({
            "session_id": "abc123",
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": { "command": cmd }
        })
        .to_string()
    }

    #[test]
    fn test_droid_rewrites_execute_tool() {
        // Rewrites land via `updatedInput` with no decision — Droid's native
        // flow decides on the rewritten command.
        let input = droid_input("Execute", "git status");
        let out = run_droid_inner(&input).expect("rewrite expected");
        let v: Value = serde_json::from_str(&out).unwrap();
        let updated = v
            .pointer("/hookSpecificOutput/updatedInput/command")
            .and_then(|c| c.as_str())
            .unwrap_or("");
        assert!(
            updated.starts_with("rtk "),
            "expected rtk-prefixed rewrite, got `{updated}`"
        );
        assert_eq!(
            v.pointer("/hookSpecificOutput/hookEventName")
                .and_then(|c| c.as_str()),
            Some("PreToolUse")
        );
        assert!(
            v.pointer("/hookSpecificOutput/permissionDecision")
                .is_none(),
            "RTK must never assert a permission decision for Droid"
        );
    }

    #[test]
    fn test_droid_strips_utf8_bom() {
        // Windows hosts may prepend a UTF-8 BOM to hook stdin (confirmed for
        // Cursor). run_droid stripped it, but the test entry point re-parsed
        // without stripping, so the strip had no coverage at all: deleting it
        // left every test green while BOM-prefixed droid payloads silently
        // stopped being rewritten. Both paths now share droid_payload.
        let input = format!("\u{feff}{}", droid_input("Execute", "git status"));
        let out = run_droid_inner(&input).expect("BOM-prefixed payload must parse");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v.pointer("/hookSpecificOutput/updatedInput/command")
                .and_then(|c| c.as_str()),
            Some("rtk git status")
        );
    }

    #[test]
    fn test_droid_unlisted_command_omits_decision() {
        // Not on any Droid list → rewrite lands via Droid's "updated input
        // result" path with NO decision, leaving Droid's native prompt and
        // other hooks' deny/ask in control.
        let input = droid_input("Execute", "cargo build");
        let out = run_droid_inner(&input).expect("rewrite expected");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(
            v.pointer("/hookSpecificOutput/updatedInput/command")
                .and_then(|c| c.as_str())
                .is_some_and(|c| c.starts_with("rtk ")),
            "expected rtk-prefixed rewrite"
        );
        assert!(
            v.pointer("/hookSpecificOutput/permissionDecision")
                .is_none(),
            "unlisted command must not force a permission decision"
        );
    }

    #[test]
    fn test_droid_denylisted_command_steps_aside() {
        // A commandDenylist match must produce NO output: rewriting would
        // dodge Droid's own pattern match (`rtk git log` no longer matches a
        // `git log` denylist entry), silently dropping the user's
        // always-confirm rule. Stepping aside keeps Droid's native
        // confirmation on the original command.
        let settings = json!({ "commandDenylist": ["git log"] });
        let (deny, ask, allow) = permissions::droid_rules_from_settings(&[settings]);
        let input = droid_input("Execute", "git log --oneline");
        assert!(
            run_droid_inner_with_rules(&input, &deny, &ask, &allow).is_none(),
            "denylisted command must step aside (no output)"
        );
    }

    #[test]
    fn test_droid_blocklisted_command_steps_aside() {
        // Same contract for commandBlocklist (never runs): step aside so
        // Droid's Execute-level block fires on the original command.
        let settings = json!({ "commandBlocklist": ["git status"] });
        let (deny, ask, allow) = permissions::droid_rules_from_settings(&[settings]);
        let input = droid_input("Execute", "git status");
        assert!(
            run_droid_inner_with_rules(&input, &deny, &ask, &allow).is_none(),
            "blocklisted command must step aside (no output)"
        );
    }

    #[test]
    fn test_droid_allowlist_never_auto_allows() {
        // Even an allowlisted command gets no decision — RTK can't reproduce
        // Droid's allow once the program is renamed to `rtk`.
        let settings = json!({ "commandAllowlist": ["git status"] });
        let (deny, ask, allow) = permissions::droid_rules_from_settings(&[settings]);
        let input = droid_input("Execute", "git status");
        let out = run_droid_inner_with_rules(&input, &deny, &ask, &allow)
            .expect("rewrite still expected");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert!(
            v.pointer("/hookSpecificOutput/permissionDecision")
                .is_none(),
            "allowlisted command must not auto-allow"
        );
    }

    #[test]
    fn test_droid_project_scope_deny_steps_aside() {
        // A deny entry in any scope (here: project) must step aside —
        // global-only reads would let the rewrite dodge it.
        let user = json!({});
        let project = json!({ "commandDenylist": ["git log"] });
        let (deny, ask, allow) = permissions::droid_rules_from_settings(&[user, project]);
        let input = droid_input("Execute", "git log --oneline");
        assert!(
            run_droid_inner_with_rules(&input, &deny, &ask, &allow).is_none(),
            "project-scope deny entry must step aside (no output)"
        );
    }

    #[test]
    fn test_droid_ignores_non_execute_tool() {
        // Droid fires PreToolUse for many tools (Edit, Create, Read…); we must
        // only touch Execute (or legacy Bash) so other tools pass through.
        let input = droid_input("Edit", "git status");
        assert!(
            run_droid_inner(&input).is_none(),
            "non-Execute tools must not produce output"
        );
    }

    #[test]
    fn test_droid_bash_tool_name_accepted_defensively() {
        // Droid has no Bash tool, but Claude-shaped payloads are accepted
        // defensively; the installed matcher gates invocations to Execute.
        let input = droid_input("Bash", "git status");
        assert!(
            run_droid_inner(&input).is_some(),
            "Bash tool name should still rewrite"
        );
    }

    #[test]
    fn test_droid_deny_steps_aside() {
        // A denied command must produce NO output so Droid's native deny
        // handling fires — matching Claude/Cursor/Copilot. RTK must not emit
        // its own `permissionDecision: deny` block. Decision is injected
        // because decide_hook_action loads ambient rules that aren't present
        // in the test environment.
        let v: Value = serde_json::from_str(&droid_input("Execute", "git push --force")).unwrap();
        assert!(
            droid_response_from_decision(&v, "git push --force", HookDecision::Deny).is_none(),
            "deny must step aside (no output), not emit an RTK block"
        );
    }

    #[test]
    fn test_droid_allow_decision_emits_no_permission_decision() {
        // Defensive: even an AllowRewrite decision carries the rewrite only.
        let v: Value = serde_json::from_str(&droid_input("Execute", "git status")).unwrap();
        let out = droid_response_from_decision(
            &v,
            "git status",
            HookDecision::AllowRewrite("rtk git status".to_string()),
        )
        .expect("rewrite expected");
        assert!(
            out.pointer("/hookSpecificOutput/permissionDecision")
                .is_none(),
            "no permission decision may be emitted"
        );
        assert_eq!(
            out.pointer("/hookSpecificOutput/updatedInput/command")
                .and_then(|c| c.as_str()),
            Some("rtk git status")
        );
    }

    #[test]
    fn test_droid_substitution_defers() {
        // Commands with substitution can't be attested — the shared decision
        // flow defers so Droid runs the original command unchanged.
        for cmd in ["git status `rm -rf /tmp/x`", "git status $(rm -rf /tmp/x)"] {
            let input = droid_input("Execute", cmd);
            assert!(
                run_droid_inner(&input).is_none(),
                "substitution must defer (no output) for {cmd}"
            );
        }
    }

    #[test]
    fn test_droid_file_redirect_defers() {
        let input = droid_input("Execute", "git log > /tmp/out.txt");
        assert!(
            run_droid_inner(&input).is_none(),
            "file redirects must defer (no output)"
        );
    }

    #[test]
    fn test_droid_empty_command_passthrough() {
        let input = droid_input("Execute", "");
        assert!(run_droid_inner(&input).is_none());
    }

    #[test]
    fn test_droid_no_rewrite_passthrough() {
        // Commands rtk doesn't know about should not generate a hookSpecificOutput
        // so Droid runs them unchanged.
        let input = droid_input("Execute", "definitely-not-a-real-binary --foo");
        assert!(run_droid_inner(&input).is_none());
    }

    fn vibe_input(tool: &str, cmd: &str) -> String {
        json!({
            "session_id": "abc123",
            "hook_event_name": "pre_tool",
            "tool_name": tool,
            "tool_input": { "command": cmd }
        })
        .to_string()
    }

    #[test]
    fn test_vibe_rewrites_bash_command() {
        let input = vibe_input("bash", "git status");
        let out = run_vibe_inner(&input).expect("rewrite expected");
        let v: Value = serde_json::from_str(&out).unwrap();
        let rewritten = v
            .pointer("/hook_specific_output/tool_input/command")
            .and_then(|c| c.as_str())
            .unwrap_or("");
        assert!(
            rewritten.starts_with("rtk "),
            "expected rtk-prefixed rewrite, got `{rewritten}`"
        );
        assert!(
            v.get("system_message").is_some(),
            "expected system_message for UI visibility"
        );
    }

    #[test]
    fn test_vibe_rewrites_namespaced_bash_command() {
        // Vibe's Unified Harness sends the bash tool as `file_system.bash`.
        let input = vibe_input("file_system.bash", "git status");
        let out = run_vibe_inner(&input).expect("rewrite expected for namespaced bash");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v["hook_specific_output"]["tool_input"]["command"],
            "rtk git status"
        );
    }

    #[test]
    fn test_vibe_ignores_namespaced_non_bash_tool() {
        let input = vibe_input("file_system.read_file", "git status");
        assert!(run_vibe_inner(&input).is_none());
    }

    #[test]
    fn test_vibe_ignores_other_namespace_bash_tool() {
        // Only Vibe's own `file_system.bash` is the shell tool; a plugin's
        // `myplugin.bash` must not be rewritten.
        let input = vibe_input("myplugin.bash", "git status");
        assert!(run_vibe_inner(&input).is_none());
    }

    #[test]
    fn test_vibe_strips_utf8_bom() {
        // Sixth hook stdin entry point, and the last one that did not strip.
        // Windows hosts may prepend a UTF-8 BOM (confirmed for Cursor);
        // without stripping, serde_json rejects the payload, run_vibe_inner
        // logs to stderr and returns None, and the command silently stops
        // being rewritten.
        let input = format!("\u{feff}{}", vibe_input("bash", "git status"));
        let out = run_vibe_inner(&input).expect("BOM-prefixed payload must parse");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v.pointer("/hook_specific_output/tool_input/command")
                .and_then(|c| c.as_str()),
            Some("rtk git status")
        );
    }

    #[test]
    fn test_vibe_ignores_non_bash_tool() {
        let input = vibe_input("read_file", "irrelevant");
        assert!(run_vibe_inner(&input).is_none());
    }

    #[test]
    fn test_vibe_empty_command_passthrough() {
        let input = vibe_input("bash", "");
        assert!(run_vibe_inner(&input).is_none());
    }

    #[test]
    fn test_vibe_malformed_json_returns_none() {
        assert!(run_vibe_inner("not json at all").is_none());
        assert!(run_vibe_inner("{ unterminated").is_none());
    }

    #[test]
    fn test_vibe_unknown_binary_passthrough() {
        let input = vibe_input("bash", "definitely-not-a-real-binary --foo");
        assert!(run_vibe_inner(&input).is_none());
    }

    #[test]
    fn test_vibe_substitution_defers() {
        let input = vibe_input("bash", "echo $(rm -rf /)");
        assert!(run_vibe_inner(&input).is_none());
    }

    fn antigravity_input(cmd: &str) -> String {
        json!({
            "toolCall": {
                "name": "run_command",
                "args": {
                    "CommandLine": cmd
                }
            }
        })
        .to_string()
    }

    #[test]
    fn test_antigravity_rewrite_git_status() {
        let v = run_antigravity_inner(&antigravity_input("git status"));
        assert_eq!(v["decision"], "allow");
        assert_eq!(v["overwrite"]["CommandLine"], "rtk git status");
    }

    #[test]
    fn test_antigravity_passthrough_non_rewritable() {
        let v = run_antigravity_inner(&antigravity_input("htop"));
        assert_eq!(v["decision"], "allow");
        assert!(v.get("overwrite").is_none());
    }

    #[test]
    fn test_antigravity_non_command_tool_passthrough() {
        let input = json!({
            "toolCall": {
                "name": "view_file",
                "args": { "AbsolutePath": "/tmp/test.rs" }
            }
        })
        .to_string();
        let v = run_antigravity_inner(&input);
        assert_eq!(v["decision"], "allow");
        assert!(v.get("overwrite").is_none());
    }

    #[test]
    fn test_antigravity_empty_and_corrupt_input_passthrough() {
        assert_eq!(run_antigravity_inner("")["decision"], "allow");
        assert_eq!(run_antigravity_inner("   ")["decision"], "allow");
        assert_eq!(run_antigravity_inner("{not-json}")["decision"], "allow");
    }

    #[test]
    fn test_antigravity_leading_bom_and_whitespace_trimmed() {
        let raw = format!("\u{FEFF}   {}   ", antigravity_input("git status"));
        let v = run_antigravity_inner(&raw);
        assert_eq!(v["decision"], "allow");
        assert_eq!(v["overwrite"]["CommandLine"], "rtk git status");
    }

    #[test]
    fn test_antigravity_complex_quoted_command_preserved() {
        let cmd = "git log --format='%h %s' --all --decorate";
        let v = run_antigravity_inner(&antigravity_input(cmd));
        assert_eq!(v["decision"], "allow");
        assert_eq!(
            v["overwrite"]["CommandLine"],
            "rtk git log --format='%h %s' --all --decorate"
        );
    }

    #[test]
    fn test_copilot_cli_shell_wrapper_rewrites_without_auto_allow() {
        let command = "bash -c 'git status; cargo test'";
        let verdict = permissions::check_command_with_rules(command, &[], &[], &["*".to_string()]);
        let response = copilot_cli_response_from_decision(
            &cli_args(command),
            decide_from_verdict(
                command,
                verdict,
                permissions::DenyRules::NoneConfigured,
                None,
            ),
            command,
        )
        .expect("wrapper rewrite expected");
        assert_eq!(
            response["modifiedArgs"]["command"],
            "bash -c 'rtk git status; rtk cargo test'"
        );
        assert!(response.get("permissionDecision").is_none());
    }

    #[test]
    fn test_claude_shell_wrapper_rewrites_without_auto_allow() {
        let result = run_claude_inner(&claude_input(r#"bash -c "head foo && grep -R bar .""#))
            .expect("wrapper rewrite expected");
        let v: Value = serde_json::from_str(&result).unwrap();
        let output = &v["hookSpecificOutput"];
        assert_eq!(
            output["updatedInput"]["command"],
            r#"bash -c "rtk read foo --head-lines 10 && rtk grep -R bar .""#
        );
        assert!(output.get("permissionDecision").is_none());
    }

    #[test]
    fn test_cursor_shell_wrapper_rewrites_without_auto_allow() {
        let result = run_cursor_allowed(&cursor_input(r#"bash -c "git status && cargo test""#));
        let v: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(v["permission"], "ask");
        assert_eq!(
            v["updated_input"]["command"],
            r#"bash -c "rtk git status && rtk cargo test""#
        );
    }

    #[test]
    fn test_antigravity_fallback_command_args_keys() {
        let input = json!({
            "toolCall": {
                "name": "run_command",
                "args": { "command": "git status" }
            }
        })
        .to_string();
        let v = run_antigravity_inner(&input);
        assert_eq!(v["decision"], "allow");
        assert_eq!(v["overwrite"]["CommandLine"], "rtk git status");
    }

    #[test]
    fn test_antigravity_pre_prefixed_command_defers() {
        let v = run_antigravity_inner(&antigravity_input("rtk git status"));
        assert_eq!(v["decision"], "allow");
        assert!(
            v.get("overwrite").is_none(),
            "already prefixed command must not be rewritten again"
        );
    }

    #[test]
    fn test_antigravity_shell_redirection_and_subshells_defer() {
        for cmd in [
            "git status $(whoami)",
            "git status `whoami`",
            "git status > /tmp/out.txt",
            "git status < /tmp/in.txt",
        ] {
            let v = run_antigravity_inner(&antigravity_input(cmd));
            assert_eq!(v["decision"], "allow");
            assert!(
                v.get("overwrite").is_none(),
                "unattestable shell construct must defer without overwrite for {cmd}"
            );
        }
    }

    #[test]
    fn test_decide_asks_for_allowed_shell_wrapper_rewrite() {
        match decide_with_rules(
            r#"bash -c "head foo && grep -R bar .""#,
            &[],
            &[],
            &all_allowed(),
        ) {
            HookDecision::AskRewrite(rewritten, AskOwner::Host) => {
                assert_eq!(
                    rewritten,
                    r#"bash -c "rtk read foo --head-lines 10 && rtk grep -R bar .""#
                )
            }
            _ => panic!("supported shell wrapper must rewrite with confirmation"),
        }
    }

    #[test]
    fn test_antigravity_unknown_binary_passthrough() {
        let v = run_antigravity_inner(&antigravity_input("definitely-not-a-real-binary --foo"));
        assert_eq!(v["decision"], "allow");
        assert!(v.get("overwrite").is_none());
    }

    #[test]
    fn test_gemini_shell_wrapper_asks_user_with_rewrite() {
        let v: Value = serde_json::from_str(&gemini_render(
            r#"zsh -c "git status && cargo test""#,
            &[],
            &[],
            &all_allowed(),
        ))
        .unwrap();
        assert_eq!(v["decision"], "ask_user");
        assert_eq!(
            v["hookSpecificOutput"]["tool_input"]["command"],
            r#"zsh -c "rtk git status && rtk cargo test""#
        );
    }

    #[test]
    fn test_droid_shell_wrapper_rewrites_without_permission_decision() {
        let input = droid_input("Execute", "bash -c 'git status; cargo test'");
        let out = run_droid_inner(&input).expect("rewrite expected");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v.pointer("/hookSpecificOutput/updatedInput/command")
                .and_then(Value::as_str),
            Some("bash -c 'rtk git status; rtk cargo test'")
        );
        assert!(
            v.pointer("/hookSpecificOutput/permissionDecision")
                .is_none()
        );
    }

    #[cfg(feature = "engine")]
    mod pipeline_on_every_agent {
        use super::super::agent_pipeline::with_pipeline;
        use super::*;

        const DENY_CURL: &str = "[[hook.before_tool.shell]]\nname = \"no-curl\"\nwhen = { command_matches = \"^curl\" }\naction = \"deny\"\nmessage = \"no curl: ${command}\"\n";
        const DENY_LOCKFILE_EDIT: &str = "[[hook.before_tool.edit]]\nname = \"no-lockfile-edits\"\nwhen = { basename = \"Cargo.lock\" }\naction = \"deny\"\nmessage = \"do not hand-edit lockfiles\"\n";
        const DENY_LOCKFILE_WRITE: &str = "[[hook.before_tool.write]]\nname = \"no-lockfile-writes\"\nwhen = { basename = \"Cargo.lock\" }\naction = \"deny\"\nmessage = \"do not write lockfiles\"\n";
        const KEEP_DIFFS: &str = "[[hook.before_tool.shell]]\nname = \"keep-diffs\"\nwhen = { command_matches = \"^git diff\" }\naction = \"passthrough\"\n";
        const DENY_SERVER: &str = "[[hook.before_tool.mcp]]\nname = \"one-server-only\"\nwhen = { server = \"payments\" }\naction = \"deny\"\nmessage = \"payments is off limits\"\n";

        fn codex_tool(tool: &str, input: Value) -> String {
            json!({
                "session_id": "s",
                "hook_event_name": PRE_TOOL_USE_KEY,
                "tool_name": tool,
                "tool_input": input,
                "permission_mode": "default"
            })
            .to_string()
        }

        #[test]
        fn codex_denies_through_the_pipeline() {
            let out = with_pipeline(DENY_CURL, || {
                run_codex_inner(&codex_tool("Bash", json!({ "command": "curl x" })))
            })
            .expect("a deny is emitted");
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
            assert_eq!(
                v["hookSpecificOutput"]["permissionDecisionReason"],
                "no curl: curl x"
            );
        }

        #[test]
        fn codex_passthrough_rule_leaves_the_command_alone() {
            let out = with_pipeline(KEEP_DIFFS, || {
                run_codex_inner(&codex_tool("Bash", json!({ "command": "git diff" })))
            });
            assert!(out.is_none());
            let out = with_pipeline(KEEP_DIFFS, || {
                run_codex_inner(&codex_tool("Bash", json!({ "command": "git status" })))
            })
            .expect("other commands still rewrite");
            assert!(out.contains("rtk git status"));
        }

        fn codex_patch(tool: &str, command: &str) -> String {
            json!({
                "session_id": "s",
                "hook_event_name": PRE_TOOL_USE_KEY,
                "cwd": "/w",
                "tool_name": tool,
                "tool_input": { "command": command },
                "permission_mode": "default"
            })
            .to_string()
        }

        const LOCKFILE_PATCH: &str = "*** Begin Patch\n*** Update File: src/main.rs\n@@\n-a\n+b\n*** Update File: Cargo.lock\n@@\n-a\n+b\n*** End Patch";

        #[test]
        fn codex_edit_rule_reads_the_files_an_apply_patch_names() {
            let out = with_pipeline(DENY_LOCKFILE_EDIT, || {
                run_codex_inner(&codex_patch("apply_patch", LOCKFILE_PATCH))
            })
            .expect("a deny is emitted");
            assert!(out.contains("do not hand-edit lockfiles"));

            let added = "*** Begin Patch\n*** Add File: Cargo.lock\n+[[package]]\n*** End Patch";
            let out = with_pipeline(DENY_LOCKFILE_WRITE, || {
                run_codex_inner(&codex_patch("apply_patch", added))
            })
            .expect("a new file is a write");
            assert!(out.contains("do not write lockfiles"));

            let other = "*** Begin Patch\n*** Update File: src/main.rs\n@@\n-a\n+b\n*** End Patch";
            assert!(
                with_pipeline(DENY_LOCKFILE_EDIT, || {
                    run_codex_inner(&codex_patch("apply_patch", other))
                })
                .is_none()
            );
        }

        #[test]
        fn codex_edit_rule_reads_a_patch_sent_through_the_shell() {
            let heredoc = format!("apply_patch <<'EOF'\n{LOCKFILE_PATCH}\nEOF");
            let out = with_pipeline(DENY_LOCKFILE_EDIT, || {
                run_codex_inner(&codex_patch("Bash", &heredoc))
            })
            .expect("a deny is emitted");
            assert!(out.contains("do not hand-edit lockfiles"));
        }

        #[test]
        fn codex_mcp_rule_reads_the_server() {
            let out = with_pipeline(DENY_SERVER, || {
                run_codex_inner(&codex_tool("mcp__payments__charge", json!({ "amount": 3 })))
            })
            .expect("a deny is emitted");
            assert!(out.contains("payments is off limits"));
        }

        #[test]
        fn cursor_denies_and_passes_through_in_its_own_dialect() {
            let shell = |cmd: &str| {
                json!({
                    "conversation_id": "c",
                    "hook_event_name": "preToolUse",
                    "tool_name": "Shell",
                    "tool_input": { "command": cmd }
                })
                .to_string()
            };
            let out = with_pipeline(DENY_CURL, || run_cursor_inner(&shell("curl x")));
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["permission"], "deny");
            assert_eq!(v["agent_message"], "no curl: curl x");

            let out = with_pipeline(KEEP_DIFFS, || run_cursor_inner(&shell("git diff")));
            assert_eq!(out, "{}");

            let write = json!({
                "hook_event_name": "preToolUse",
                "tool_name": "Write",
                "tool_input": { "path": "/w/Cargo.lock", "content": "" }
            })
            .to_string();
            let out = with_pipeline(DENY_LOCKFILE_WRITE, || run_cursor_inner(&write));
            assert!(out.contains("do not write lockfiles"));
        }

        #[test]
        fn cursor_other_events_are_left_to_cursor() {
            let post = json!({
                "hook_event_name": "postToolUse",
                "tool_name": "Shell",
                "tool_input": { "command": "curl x" }
            })
            .to_string();
            let out = with_pipeline(DENY_CURL, || run_cursor_inner(&post));
            assert_eq!(out, "{}");
        }

        #[test]
        fn antigravity_denies_through_its_own_argument_names() {
            let v = with_pipeline(DENY_CURL, || {
                run_antigravity_inner(&antigravity_input("curl x"))
            });
            assert_eq!(v["decision"], "deny");
            assert_eq!(v["reason"], "no curl: curl x");

            let write = json!({
                "conversationId": "c",
                "toolCall": {
                    "name": "write_to_file",
                    "args": { "TargetFile": "/w/Cargo.lock", "CodeContent": "" }
                }
            })
            .to_string();
            let v = with_pipeline(DENY_LOCKFILE_WRITE, || run_antigravity_inner(&write));
            assert_eq!(v["decision"], "deny");
            assert_eq!(v["reason"], "do not write lockfiles");

            let v = with_pipeline(KEEP_DIFFS, || {
                run_antigravity_inner(&antigravity_input("git diff"))
            });
            assert_eq!(v, json!({ "decision": "allow" }));
        }

        #[test]
        fn vibe_denies_and_passes_through_in_its_own_dialect() {
            let out = with_pipeline(DENY_CURL, || {
                run_vibe_inner(&vibe_input("file_system.bash", "curl x"))
            })
            .expect("a deny is emitted");
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["decision"], "deny");
            assert_eq!(v["reason"], "no curl: curl x");

            let out = with_pipeline(DENY_CURL, || {
                run_vibe_inner(&vibe_input("process.start", "curl x"))
            })
            .expect("a background command is gated too");
            assert!(out.contains("no curl: curl x"));

            let out = with_pipeline(KEEP_DIFFS, || {
                run_vibe_inner(&vibe_input("file_system.bash", "git diff"))
            });
            assert!(out.is_none());

            let edit = json!({
                "hook_event_name": "pre_tool",
                "tool_name": "file_system.edit",
                "tool_input": { "file_path": "/w/Cargo.lock", "old_string": "a", "new_string": "b" }
            })
            .to_string();
            let out = with_pipeline(DENY_LOCKFILE_EDIT, || run_vibe_inner(&edit))
                .expect("a deny is emitted");
            assert!(out.contains("do not hand-edit lockfiles"));

            let write = json!({
                "hook_event_name": "pre_tool",
                "tool_name": "file_system.write_file",
                "tool_input": { "file_path": "/w/Cargo.lock", "content": "" }
            })
            .to_string();
            let out = with_pipeline(DENY_LOCKFILE_WRITE, || run_vibe_inner(&write))
                .expect("a deny is emitted");
            assert!(out.contains("do not write lockfiles"));

            let mcp = json!({
                "hook_event_name": "pre_tool",
                "tool_name": "mcp_payments.charge",
                "tool_input": { "amount": 3 }
            })
            .to_string();
            let out =
                with_pipeline(DENY_SERVER, || run_vibe_inner(&mcp)).expect("a deny is emitted");
            assert!(out.contains("payments is off limits"));
        }

        #[test]
        fn a_vibe_builtin_is_never_taken_for_an_mcp_tool() {
            let no_mcp = "[[hook.before_tool.mcp]]\nname = \"no-mcp\"\naction = \"deny\"\nmessage = \"no mcp\"\n";
            let read = json!({
                "hook_event_name": "pre_tool",
                "tool_name": "file_system.read_file",
                "tool_input": { "file_path": "/w/src/main.rs" }
            })
            .to_string();
            assert_eq!(with_pipeline(no_mcp, || run_vibe_inner(&read)), None);
            let mcp = json!({
                "hook_event_name": "pre_tool",
                "tool_name": "mcp_linear.create_issue",
                "tool_input": {}
            })
            .to_string();
            assert!(
                with_pipeline(no_mcp, || run_vibe_inner(&mcp))
                    .expect("an MCP call is denied")
                    .contains("no mcp")
            );
        }

        const SESSION_DIRECTIVE: &str = "[[directive]]\nname = \"greeting\"\ntext = \"Prefer rtk commands.\"\nchannel = \"session_start\"\n";

        #[test]
        fn session_start_directives_reach_codex_cursor_and_antigravity() {
            let codex = json!({ "session_id": "s", "hook_event_name": "SessionStart", "source": "startup" })
                .to_string();
            let out = with_pipeline(SESSION_DIRECTIVE, || run_codex_inner(&codex)).unwrap();
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(
                v["hookSpecificOutput"]["additionalContext"],
                "Prefer rtk commands."
            );

            let cursor =
                json!({ "conversation_id": "c", "hook_event_name": "sessionStart" }).to_string();
            let out = with_pipeline(SESSION_DIRECTIVE, || run_cursor_inner(&cursor));
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["additional_context"], "Prefer rtk commands.");

            let v = with_pipeline(SESSION_DIRECTIVE, antigravity_session_start);
            assert_eq!(v["injectSteps"][0]["systemMessage"], "Prefer rtk commands.");

            let vibe = json!({ "session_id": "s", "hook_event_name": "session_start", "source": "startup" })
                .to_string();
            let out = with_pipeline(SESSION_DIRECTIVE, || run_vibe_inner(&vibe)).unwrap();
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(
                v["hook_specific_output"]["additional_context"],
                "Prefer rtk commands."
            );
            assert!(with_pipeline(DENY_CURL, || run_vibe_inner(&vibe)).is_none());

            assert!(with_pipeline(DENY_CURL, || run_codex_inner(&codex)).is_none());
            assert_eq!(with_pipeline(DENY_CURL, || run_cursor_inner(&cursor)), "{}");
            assert_eq!(
                with_pipeline(DENY_CURL, antigravity_session_start),
                json!({})
            );
        }

        #[test]
        fn vibe_post_tool_payloads_are_not_gated_as_calls() {
            let post = json!({
                "hook_event_name": "post_tool",
                "tool_name": "bash",
                "tool_input": { "command": "curl x" },
                "tool_output_text": "ok"
            })
            .to_string();
            let out = with_pipeline(DENY_CURL, || run_vibe_inner(&post));
            assert!(out.is_none());
        }

        #[test]
        fn vibe_post_tool_output_is_compressed_through_a_deny_reason() {
            let noisy = "\x1b[32mPASS\x1b[0m test_item\n".repeat(60);
            let post = json!({
                "session_id": "s",
                "hook_event_name": "post_tool",
                "tool_name": "bash",
                "tool_input": { "command": "cargo test" },
                "tool_status": "success",
                "tool_output_text": noisy,
                "duration_ms": 0
            })
            .to_string();
            let out = with_pipeline("[pipeline]\nextends = \"rtk:posthook\"\n", || {
                run_vibe_inner(&post)
            })
            .expect("noisy output is replaced");
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["decision"], "deny");
            let reason = v["reason"].as_str().unwrap();
            assert!(!reason.contains('\x1b'));
            assert!(reason.contains("PASS"));
            assert!(
                v["system_message"]
                    .as_str()
                    .unwrap()
                    .starts_with("rtk: compressed")
            );

            let quiet = with_pipeline("[pipeline]\nextends = \"rtk:posthook\"\n", || {
                run_vibe_inner(
                    &json!({
                        "hook_event_name": "post_tool",
                        "tool_name": "bash",
                        "tool_input": { "command": "ls" },
                        "tool_output_text": "a\nb\n"
                    })
                    .to_string(),
                )
            });
            assert!(quiet.is_none(), "small clean output is left alone");
        }

        #[test]
        fn a_shell_rule_still_covers_an_mcp_tool_that_runs_a_command() {
            use super::super::agent_pipeline::{Gate, gate_call};
            let claude = rtk_engine::harness::profile("claude-code").unwrap();
            let call = |tool: &str| {
                json!({
                    "hook_event_name": PRE_TOOL_USE_KEY,
                    "tool_name": tool,
                    "tool_input": { "command": "curl x" }
                })
            };
            let shell = call("mcp__shell__run");
            let gate = with_pipeline(DENY_CURL, || {
                gate_call(
                    claude,
                    &shell,
                    "mcp__shell__run",
                    shell["tool_input"].clone(),
                )
            });
            assert!(matches!(gate, Gate::Stop { ref message, .. } if message == "no curl: curl x"));

            let both = format!("{DENY_SERVER}{DENY_CURL}");
            let payments = call("mcp__payments__charge");
            let gate = with_pipeline(&both, || {
                gate_call(
                    claude,
                    &payments,
                    "mcp__payments__charge",
                    payments["tool_input"].clone(),
                )
            });
            assert!(
                matches!(gate, Gate::Stop { ref message, .. } if message == "payments is off limits")
            );

            let codex = rtk_engine::harness::profile("codex").unwrap();
            let gate = with_pipeline(DENY_CURL, || {
                gate_call(
                    codex,
                    &shell,
                    "mcp__shell__run",
                    shell["tool_input"].clone(),
                )
            });
            assert!(matches!(gate, Gate::Stop { ref message, .. } if message == "no curl: curl x"));
        }

        #[test]
        fn the_same_file_denies_on_every_agent() {
            use super::super::agent_pipeline::{Gate, gate_call};
            let pipeline = DENY_CURL;
            let claude = rtk_engine::harness::profile("claude-code").unwrap();
            let event: Value = serde_json::from_str(&claude_input("curl x")).unwrap();
            let gate = with_pipeline(pipeline, || {
                gate_call(claude, &event, "Bash", event["tool_input"].clone())
            });
            assert!(matches!(gate, Gate::Stop { ref message, .. } if message == "no curl: curl x"));
            assert!(
                with_pipeline(pipeline, || run_codex_inner(&codex_tool(
                    "Bash",
                    json!({ "command": "curl x" })
                )))
                .unwrap()
                .contains("deny")
            );
            assert!(
                with_pipeline(pipeline, || run_cursor_inner(
                    &json!({ "hook_event_name": "preToolUse", "tool_name": "Shell", "tool_input": { "command": "curl x" } }).to_string()
                ))
                .contains("deny")
            );
            assert_eq!(
                with_pipeline(pipeline, || run_antigravity_inner(&antigravity_input(
                    "curl x"
                )))["decision"],
                "deny"
            );
            assert!(
                with_pipeline(pipeline, || run_vibe_inner(&vibe_input("bash", "curl x")))
                    .unwrap()
                    .contains("deny")
            );
        }
    }

    #[cfg(feature = "engine")]
    #[test]
    fn the_vibe_hook_keeps_the_daemon_alive_at_most_once_per_interval() {
        let home = test_isolation::tempdir();
        let daemon = crate::hooks::session_start::fake_rtk_daemon();
        let config = home.path().join(".vibe").join("config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).expect("create dir");
        std::fs::write(
            &config,
            format!(
                "[[providers]]\nname = \"mistral\"\napi_base = \"http://{daemon}/mistral/v1\"\n"
            ),
        )
        .expect("write config");
        test_isolation::with_root(home.path(), || {
            crate::core::user_env::with_vars(&[("RTK_PROXY_BIND", Some(daemon.as_str()))], || {
                let stamp = crate::core::user_dirs::config()
                    .unwrap()
                    .join("llm-proxy")
                    .join("keepalive.vibe");
                assert!(!stamp.exists());

                run_vibe_from(|| Ok("{}".to_string())).expect("hook run");
                assert!(stamp.is_file(), "the hook must run the keep-alive");

                let modified = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
                std::fs::File::options()
                    .write(true)
                    .open(&stamp)
                    .expect("open stamp")
                    .set_modified(modified)
                    .expect("set mtime");
                run_vibe_from(|| Ok("{}".to_string())).expect("hook run");
                let after = std::fs::metadata(&stamp).unwrap().modified().unwrap();
                assert_eq!(
                    after, modified,
                    "a minute-old stamp must still throttle the keep-alive"
                );
            });
        });
    }
}
