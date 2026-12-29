//! Filters pip and uv package manager output.

use crate::core::guard::never_worse;
use crate::core::shell::{display_args, with_args};
use crate::core::stream::{CaptureResult, exec_capture};
use crate::core::tracking;
use crate::core::truncate::{CAP_INVENTORY, CAP_LIST};
use crate::core::utils::{resolved_command, tool_exists};
use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    version: String,
    #[serde(default)]
    latest_version: Option<String>,
}

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    // The user ran `pip` — run `pip` so RTK stays transparent and reports the
    // *same* environment the bare command would. Only fall back to `uv pip` when
    // `pip` genuinely isn't on PATH (uv-only environments). Auto-substituting
    // `uv pip` unconditionally made `pip list` show uv's discovered env instead
    // of the active one — often just the 2-package base interpreter.
    let use_uv = !tool_exists("pip") && tool_exists("uv");
    let base_cmd = if use_uv { "uv" } else { "pip" };

    if verbose > 0 && use_uv {
        eprintln!("pip not found — falling back to `uv pip`");
    }

    // Detect subcommand
    let subcommand = args.first().map(|s| s.as_str()).unwrap_or("");

    let (cmd_str, filtered, exit_code) = match subcommand {
        "list" => run_list(base_cmd, &args[1..], verbose)?,
        "outdated" => run_outdated(base_cmd, &args[1..], verbose)?,
        "install" | "uninstall" | "show" => {
            // Passthrough for write operations
            run_passthrough(base_cmd, args, verbose)?
        }
        _ => {
            // Unknown subcommand: passthrough to pip/uv
            run_passthrough(base_cmd, args, verbose)?
        }
    };

    let words = display_args(args);
    timer.track(
        &with_args(prog_label(base_cmd), &words),
        &with_args("rtk pip", &words),
        &cmd_str,
        &filtered,
    );

    Ok(exit_code)
}

/// `base_cmd` is already "pip" on the plain path, so a hardcoded "pip" after
/// it doubled up as "pip pip list" (#4050).
fn prog_label(base_cmd: &str) -> &'static str {
    if base_cmd == "uv" { "uv pip" } else { "pip" }
}

fn run_list(base_cmd: &str, args: &[String], verbose: u8) -> Result<(String, String, i32)> {
    let mut cmd = resolved_command(base_cmd);

    if base_cmd == "uv" {
        cmd.arg("pip");
    }

    cmd.arg("list").arg("--format=json");

    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!("Running: {} list --format=json", prog_label(base_cmd));
    }

    let result = exec_capture(&mut cmd)
        .with_context(|| format!("Failed to run {} list", prog_label(base_cmd)))?;

    let raw = format!("{}\n{}", result.stdout, result.stderr);

    if result.exit_code != 0 {
        return Ok(emit_failed(&result, raw));
    }

    let filtered = never_worse(&raw, &filter_pip_list(&result.stdout)).to_string();
    println!("{}", filtered);

    Ok((raw, filtered, result.exit_code))
}

fn run_outdated(base_cmd: &str, args: &[String], verbose: u8) -> Result<(String, String, i32)> {
    let mut cmd = resolved_command(base_cmd);

    if base_cmd == "uv" {
        cmd.arg("pip");
    }

    cmd.arg("list").arg("--outdated").arg("--format=json");

    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!(
            "Running: {} list --outdated --format=json",
            prog_label(base_cmd)
        );
    }

    let result = exec_capture(&mut cmd)
        .with_context(|| format!("Failed to run {} list --outdated", prog_label(base_cmd)))?;

    let raw = format!("{}\n{}", result.stdout, result.stderr);

    if result.exit_code != 0 {
        return Ok(emit_failed(&result, raw));
    }

    let filtered = never_worse(&raw, &filter_pip_outdated(&result.stdout)).to_string();
    println!("{}", filtered);

    Ok((raw, filtered, result.exit_code))
}

/// pip itself failed (bad option, broken environment): its stdout/stderr are
/// the answer, so pass them through untouched instead of filtering an empty
/// or partial stdout into a JSON parse error that hides pip's own message.
fn emit_failed(result: &CaptureResult, raw: String) -> (String, String, i32) {
    print!("{}", result.stdout);
    eprint!("{}", result.stderr);
    (raw.clone(), raw, result.exit_code)
}

fn run_passthrough(base_cmd: &str, args: &[String], verbose: u8) -> Result<(String, String, i32)> {
    let mut cmd = resolved_command(base_cmd);

    if base_cmd == "uv" {
        cmd.arg("pip");
    }

    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!("Running: {} {}", prog_label(base_cmd), args.join(" "));
    }

    let result = exec_capture(&mut cmd)
        .with_context(|| format!("Failed to run {} {}", prog_label(base_cmd), args.join(" ")))?;

    let raw = format!("{}\n{}", result.stdout, result.stderr);

    print!("{}", result.stdout);
    eprint!("{}", result.stderr);

    Ok((raw.clone(), raw, result.exit_code))
}

/// Filter pip list JSON output
fn filter_pip_list(output: &str) -> String {
    let packages: Vec<Package> = match serde_json::from_str(output) {
        Ok(p) => p,
        // Not JSON: the user asked pip for another format (`--format=freeze`
        // after the injected `--format=json` wins), so the raw output is the
        // answer. Never replace it with a parse error.
        Err(_) => return output.trim_end().to_string(),
    };

    if packages.is_empty() {
        return "pip list: No packages installed".to_string();
    }

    let mut result = String::new();
    result.push_str(&format!("pip list: {} packages\n", packages.len()));

    // Group by first letter for easier scanning
    let mut by_letter: std::collections::HashMap<char, Vec<&Package>> =
        std::collections::HashMap::new();

    for pkg in &packages {
        let first_char = pkg.name.chars().next().unwrap_or('?').to_ascii_lowercase();
        by_letter.entry(first_char).or_default().push(pkg);
    }

    let mut letters: Vec<_> = by_letter.keys().collect();
    letters.sort();

    // `pip list` is an inventory query — dependency audits need every package
    // visible. The compression here is structural (drop the alignment padding,
    // group by initial); the per-group cap is just a safety bound for
    // pathological environments, not a normal-case truncation.
    const MAX_PER_LETTER: usize = CAP_INVENTORY;
    for letter in letters {
        let pkgs = by_letter.get(letter).unwrap();
        result.push_str(&format!("\n[{}]\n", letter.to_uppercase()));

        for pkg in pkgs.iter().take(MAX_PER_LETTER) {
            result.push_str(&format!("  {} ({})\n", pkg.name, pkg.version));
        }

        if pkgs.len() > MAX_PER_LETTER {
            result.push_str(&format!("  ... +{} more\n", pkgs.len() - MAX_PER_LETTER));
        }
    }

    result.trim().to_string()
}

/// Filter pip outdated JSON output
fn filter_pip_outdated(output: &str) -> String {
    let packages: Vec<Package> = match serde_json::from_str(output) {
        Ok(p) => p,
        // Same raw fallback as `filter_pip_list`: non-JSON output is what
        // the user asked pip for, not an error to report instead of it.
        Err(_) => return output.trim_end().to_string(),
    };

    if packages.is_empty() {
        return "pip outdated: All packages up to date".to_string();
    }

    let mut result = String::new();
    result.push_str(&format!("pip outdated: {} packages\n", packages.len()));

    const MAX_PIP_PACKAGES: usize = CAP_LIST;
    for (i, pkg) in packages.iter().take(MAX_PIP_PACKAGES).enumerate() {
        let latest = pkg.latest_version.as_deref().unwrap_or("unknown");
        result.push_str(&format!(
            "{}. {} ({} → {})\n",
            i + 1,
            pkg.name,
            pkg.version,
            latest
        ));
    }

    if packages.len() > MAX_PIP_PACKAGES {
        result.push_str(&format!(
            "\n... +{} more packages\n",
            packages.len() - MAX_PIP_PACKAGES
        ));
    }

    result.push_str("\n[hint] Run `pip install --upgrade <package>` to update\n");

    result.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prog_label_never_doubles_pip() {
        assert_eq!(prog_label("pip"), "pip");
        assert_eq!(prog_label("uv"), "uv pip");
    }

    #[test]
    fn test_filter_pip_list() {
        let output = r#"[
  {"name": "requests", "version": "2.31.0"},
  {"name": "pytest", "version": "7.4.0"},
  {"name": "rich", "version": "13.0.0"}
]"#;

        let result = filter_pip_list(output);
        assert!(result.contains("3 packages"));
        assert!(result.contains("requests"));
        assert!(result.contains("2.31.0"));
        assert!(result.contains("pytest"));
    }

    #[test]
    fn test_filter_pip_list_empty() {
        let output = "[]";
        let result = filter_pip_list(output);
        assert!(result.contains("No packages installed"));
    }

    #[test]
    fn test_filter_pip_list_non_json_falls_back_to_raw() {
        // `pip list --format=freeze`: the user's format wins over the
        // injected `--format=json`, so the freeze lines are the answer.
        let output = "requests==2.31.0\npytest==7.4.0\n";
        assert_eq!(filter_pip_list(output), "requests==2.31.0\npytest==7.4.0");
    }

    #[test]
    fn test_filter_pip_outdated_non_json_falls_back_to_raw() {
        let output = "Package Version Latest Type\nrequests 2.31.0 2.32.0 wheel\n";
        assert_eq!(filter_pip_outdated(output), output.trim_end());
    }

    #[test]
    fn test_filter_pip_outdated_none() {
        let output = "[]";
        let result = filter_pip_outdated(output);
        assert!(result.contains("All packages up to date"));
    }

    #[test]
    fn test_filter_pip_outdated_some() {
        let output = r#"[
  {"name": "requests", "version": "2.31.0", "latest_version": "2.32.0"},
  {"name": "pytest", "version": "7.4.0", "latest_version": "8.0.0"}
]"#;

        let result = filter_pip_outdated(output);
        assert!(result.contains("2 packages"));
        assert!(result.contains("requests"));
        assert!(result.contains("2.31.0 → 2.32.0"));
        assert!(result.contains("pytest"));
        assert!(result.contains("7.4.0 → 8.0.0"));
    }
}
