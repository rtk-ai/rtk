//! Filters Netlify CLI output down to the lines an agent actually needs.

use crate::cmds::system::{json_cmd, log_cmd};
use crate::core::runner;
use crate::core::shell::display_args;
use crate::core::utils::{resolved_command, strip_ansi};
use anyhow::Result;
use regex::Regex;
use std::sync::LazyLock;

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    let mut cmd = resolved_command("netlify");
    cmd.args(args);

    if verbose > 0 {
        eprintln!("Running: netlify {}", display_args(args));
    }

    let kind = command_kind(args);
    let options = if kind == CommandKind::Api {
        runner::RunOptions::stdout_only().tee("netlify-api")
    } else {
        runner::RunOptions::default()
    };

    runner::run_filtered(
        cmd,
        "netlify",
        &display_args(args),
        move |output| filter_netlify(output, kind),
        options,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandKind {
    Deploy,
    Logs,
    Api,
    Env,
    Status,
    Other,
}

fn command_kind(args: &[String]) -> CommandKind {
    match first_subcommand(args).as_deref() {
        Some("deploy") => CommandKind::Deploy,
        Some("logs") => CommandKind::Logs,
        Some("api") => CommandKind::Api,
        Some("env") | Some("env:set") | Some("env:get") | Some("env:list") | Some("env:unset") => {
            CommandKind::Env
        }
        Some("status") | Some("link") => CommandKind::Status,
        _ => CommandKind::Other,
    }
}

/// Global Netlify flags that take a following value, transcribed from `netlify --help`.
const VALUE_FLAGS: &[&str] = &[
    "--cwd",
    "--auth",
    "--filter",
    "--site",
    "--account",
    "--httpProxy",
    "--http-proxy",
    "--httpProxyCertificateFilename",
    "--http-proxy-certificate-filename",
];

fn first_subcommand(args: &[String]) -> Option<String> {
    let mut tokens = args.iter().map(String::as_str).peekable();
    while let Some(token) = tokens.next() {
        if token == "--" {
            return tokens.next().map(|t| normalize_subcommand(t, &mut tokens));
        }
        if token.starts_with('-') {
            let name = token.split('=').next().unwrap_or(token);
            if !token.contains('=') && VALUE_FLAGS.contains(&name) {
                let _ = tokens.next();
            }
            continue;
        }
        return Some(normalize_subcommand(token, &mut tokens));
    }
    None
}

fn normalize_subcommand<'a>(
    token: &str,
    rest: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
) -> String {
    if token == "env" {
        if let Some(next) = rest.peek().copied() {
            if matches!(next, "set" | "get" | "list" | "unset") {
                rest.next();
                return format!("env:{next}");
            }
        }
    }
    if let Some(base) = token.strip_prefix("logs:") {
        let _ = base;
        return "logs".to_string();
    }
    token.to_string()
}

fn filter_netlify(output: &str, kind: CommandKind) -> String {
    let clean = strip_ansi(output);
    match kind {
        CommandKind::Deploy => filter_deploy(&clean),
        CommandKind::Logs => log_cmd::run_stdin_str(&clean),
        CommandKind::Api => filter_api(&clean),
        CommandKind::Env => filter_env(&clean),
        CommandKind::Status => filter_status(&clean),
        CommandKind::Other => filter_generic(&clean),
    }
}

fn filter_api(output: &str) -> String {
    let trimmed = output.trim();
    if let Ok(compact) = json_cmd::filter_json_compact(trimmed, 5) {
        return compact;
    }
    if let Some(idx) = trimmed.find(['{', '[']) {
        if let Ok(compact) = json_cmd::filter_json_compact(&trimmed[idx..], 5) {
            return compact;
        }
    }
    trimmed.to_string()
}

fn filter_deploy(output: &str) -> String {
    let mut kept = Vec::new();
    for line in output.lines() {
        if should_drop_deploy_line(line) {
            continue;
        }
        kept.push(line.trim_end());
    }
    collapse_blank_lines(&kept)
}

fn should_drop_deploy_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_banner_line(trimmed) {
        return true;
    }
    if is_spinner_or_progress(trimmed) {
        return true;
    }
    if is_per_file_upload(trimmed) {
        return true;
    }
    false
}

fn is_banner_line(trimmed: &str) -> bool {
    static BOX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[─━═\-─]{8,}$").unwrap());
    if BOX.is_match(trimmed) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "netlify deploy" | "netlify build" | "netlify cli"
    )
}

fn is_spinner_or_progress(trimmed: &str) -> bool {
    static SPINNER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏•*]+").unwrap());
    static PCT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{1,3}%\b").unwrap());
    if SPINNER.is_match(trimmed) {
        return true;
    }
    let lower = trimmed
        .trim_start_matches(['-', '*', '•', '✔', '✓', '→'])
        .trim()
        .to_ascii_lowercase();
    if lower.contains("uploading file")
        || lower.starts_with("uploading ") && lower.contains(" file")
        || lower.starts_with("hashing files")
        || lower.starts_with("looking for other existing files")
        || lower.contains("finished uploading")
        || (PCT.is_match(trimmed) && (lower.contains("upload") || lower.contains("progress")))
    {
        return true;
    }
    false
}

fn is_per_file_upload(trimmed: &str) -> bool {
    static FILE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:✔|✓|→|-)?\s*[\w./@~-]+\.[A-Za-z0-9]{1,8}$").unwrap());
    FILE.is_match(trimmed)
}

fn is_keep_env_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("set environment")
        || lower.contains("unset environment")
        || lower.contains("environment variable")
        || lower.contains("updated context")
        || lower.starts_with("set ")
        || lower.starts_with("got ")
        || lower.contains("error")
        || lower.contains("warning")
        || lower.contains("failed")
        || line.contains("http://")
        || line.contains("https://")
}

fn filter_env(output: &str) -> String {
    let kept: Vec<&str> = output
        .lines()
        .map(str::trim_end)
        .filter(|line| {
            !line.trim().is_empty() && !is_banner_line(line.trim()) && is_keep_env_line(line)
        })
        .collect();
    if kept.is_empty() {
        // Fall back to a short non-empty confirmation if the CLI printed something.
        let fallback: Vec<&str> = output
            .lines()
            .map(str::trim)
            .filter(|line| {
                !line.is_empty() && !is_banner_line(line) && !is_spinner_or_progress(line)
            })
            .take(3)
            .collect();
        return fallback.join("\n");
    }
    kept.join("\n")
}

fn filter_status(output: &str) -> String {
    let mut kept = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_banner_line(trimmed) || is_spinner_or_progress(trimmed) {
            continue;
        }
        kept.push(compress_kv(trimmed));
    }
    kept.join("\n")
}

fn compress_kv(line: &str) -> String {
    static KV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+?)\s*:\s+(.+)$").unwrap());
    if let Some(caps) = KV.captures(line) {
        format!("{}: {}", caps[1].trim(), caps[2].trim())
    } else {
        line.to_string()
    }
}

fn filter_generic(output: &str) -> String {
    let mut kept = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_end();
        if is_banner_line(trimmed.trim()) || is_spinner_or_progress(trimmed.trim()) {
            continue;
        }
        kept.push(trimmed);
    }
    collapse_blank_lines(&kept)
}

fn collapse_blank_lines(lines: &[&str]) -> String {
    let mut out = Vec::new();
    let mut blank = false;
    for line in lines {
        if line.trim().is_empty() {
            if !blank && !out.is_empty() {
                out.push("");
            }
            blank = true;
        } else {
            out.push(*line);
            blank = false;
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tracking::estimate_tokens;

    fn deploy_fixture() -> String {
        let mut files = String::new();
        for i in 0..40 {
            files.push_str(&format!("  assets/app-{i}.js\n"));
        }
        format!(
            r#"
────────────────────────────────────────────────────────────────
  Netlify Deploy
────────────────────────────────────────────────────────────────

Deploy path:        dist
Configuration path: netlify.toml

- Hashing files
- Looking for other existing files
Uploading 42 files
{files}⠋ Uploading file 12 of 42: assets/index.js
✔ Finished uploading 42 files

────────────────────────────────────────────────────────────────
  Deploy is live
────────────────────────────────────────────────────────────────

Deploy ID:            abc123def456
Unique deploy URL:    https://abc123def456--mysite.netlify.app
Website URL:          https://mysite.netlify.app
Logs:                 https://app.netlify.com/sites/mysite/deploys/abc123def456
Build status:         ready
warning: Node 18 is deprecated
"#
        )
    }

    #[test]
    fn first_subcommand_skips_global_flags() {
        let args = ["--debug", "--cwd", "./site", "deploy", "--prod"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        assert_eq!(first_subcommand(&args).as_deref(), Some("deploy"));
        assert_eq!(command_kind(&args), CommandKind::Deploy);

        let env_args = ["--auth=token", "env", "set", "FOO", "bar"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        assert_eq!(first_subcommand(&env_args).as_deref(), Some("env:set"));
        assert_eq!(command_kind(&env_args), CommandKind::Env);

        let colon = ["env:get", "FOO"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        assert_eq!(first_subcommand(&colon).as_deref(), Some("env:get"));
    }

    #[test]
    fn deploy_keeps_ids_urls_status_and_warnings() {
        let filtered = filter_netlify(&deploy_fixture(), CommandKind::Deploy);
        assert!(filtered.contains("Deploy ID:            abc123def456"));
        assert!(filtered.contains("https://abc123def456--mysite.netlify.app"));
        assert!(filtered.contains("https://mysite.netlify.app"));
        assert!(filtered.contains("Deploy is live"));
        assert!(filtered.contains("warning: Node 18 is deprecated"));
        assert!(filtered.contains("Build status:         ready"));
        assert!(!filtered.contains("assets/app-0.js"));
        assert!(!filtered.contains("Uploading 42 files"));
        assert!(!filtered.contains("Hashing files"));
        assert!(!filtered.contains("Finished uploading"));
        assert!(!filtered.contains("Netlify Deploy"));
    }

    #[test]
    fn deploy_saves_at_least_20_percent() {
        let raw = deploy_fixture();
        let filtered = filter_netlify(&raw, CommandKind::Deploy);
        let before = estimate_tokens(&raw) as f64;
        let after = estimate_tokens(&filtered) as f64;
        let savings = (before - after) / before * 100.0;
        assert!(
            savings >= 20.0,
            "savings below 20%: {savings:.1}% (before={before}, after={after})"
        );
    }

    #[test]
    fn logs_reuse_the_log_pipeline() {
        let raw = "\
2024-01-01T00:00:00Z GET / 200\n\
2024-01-01T00:00:01Z GET / 200\n\
2024-01-01T00:00:02Z GET / 200\n\
2024-01-01T00:00:03Z ERROR stack frame one\n\
2024-01-01T00:00:04Z ERROR stack frame one\n";
        let filtered = filter_netlify(raw, CommandKind::Logs);
        assert_ne!(filtered, raw);
        assert!(filtered.to_ascii_lowercase().contains("error") || filtered.contains("GET"));
    }

    #[test]
    fn api_reuses_json_compaction() {
        let raw = r#"{"deploys":[{"id":"1","url":"https://example.com"},{"id":"2"},{"id":"3"},{"id":"4"},{"id":"5"},{"id":"6","name":"extra"}]}"#;
        let filtered = filter_netlify(raw, CommandKind::Api);
        assert!(filtered.contains("deploys"));
        assert!(
            filtered.contains("+") || filtered.contains("..."),
            "{filtered}"
        );
        assert!(!filtered.contains("extra") || filtered.contains("more"));
    }

    #[test]
    fn env_keeps_the_confirmation_line() {
        let raw = r#"
────────────────────────────────────────────────────────────────
  Netlify CLI
────────────────────────────────────────────────────────────────

Current environment for site mysite in context production:
  FOO=one
  BAR=two
  BAZ=three
  QUUX=four

Set environment variable FOO to "bar" in the "production" context
"#;
        let filtered = filter_netlify(raw, CommandKind::Env);
        assert!(filtered.contains("Set environment variable FOO to \"bar\""));
        assert!(!filtered.contains("BAR=two"));
        assert!(!filtered.contains("Netlify CLI"));
    }

    #[test]
    fn status_compacts_key_value_lines() {
        let raw = r#"
────────────────────────────────────────────────────────────────
  Netlify Status
────────────────────────────────────────────────────────────────

Current site:          mysite
Netlify TOR visual:    off
Admin URL:             https://app.netlify.com/sites/mysite
Site URL:              https://mysite.netlify.app
"#;
        let filtered = filter_netlify(raw, CommandKind::Status);
        assert!(
            filtered.contains("Current site: mysite")
                || filtered.contains("Current site:          mysite")
        );
        assert!(filtered.contains("https://mysite.netlify.app"));
        assert!(!filtered.contains("────"));
    }

    #[test]
    fn errors_pass_through_on_deploy() {
        let raw = "\
────────────────────────────────────────────────────────────────
  Netlify Deploy
────────────────────────────────────────────────────────────────
Error: Deploy failed because the build script exited with 1
warning: missing environment variable API_KEY
";
        let filtered = filter_netlify(raw, CommandKind::Deploy);
        assert!(filtered.contains("Error: Deploy failed because the build script exited with 1"));
        assert!(filtered.contains("warning: missing environment variable API_KEY"));
    }
}
