use super::lexer::{TokenKind, resolve_word_text, tokenize_with_newlines};
use super::provider::{ClaudeProvider, ExtractedCommand, SessionProvider};
use super::registry::{
    Classification, classify_command, cmd_has_rtk_disabled_prefix, split_env_prefix,
};
use super::report::RtkStatus;
use crate::core::tracking::{HookOutcome, Tracker};
use anyhow::Result;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::BTreeMap;

#[derive(Default, Serialize)]
struct Totals {
    calls: usize,
    output_bytes: Option<usize>,
    missing: usize,
}

#[derive(Serialize)]
struct Row {
    command: String,
    #[serde(flatten)]
    totals: Totals,
}

#[derive(Default)]
struct Section {
    commands: BTreeMap<String, Totals>,
}

impl Section {
    fn record(&mut self, name: &str, bytes: Option<usize>) {
        let totals = self.commands.entry(name.to_owned()).or_default();
        totals.calls += 1;
        match bytes {
            Some(n) => *totals.output_bytes.get_or_insert(0) += n,
            None => totals.missing += 1,
        }
    }

    fn ranked(self, limit: usize) -> Vec<Row> {
        let mut rows: Vec<_> = self
            .commands
            .into_iter()
            .map(|(command, totals)| Row { command, totals })
            .collect();
        rows.sort_by_key(|row| Reverse((row.totals.output_bytes, row.totals.calls)));
        rows.truncate(limit);
        rows
    }
}

#[derive(Default, Serialize)]
struct Coverage {
    calls: usize,
    matched_decisions: usize,
    compound_calls: usize,
    skipped_sessions: usize,
}

#[derive(Default)]
struct Scan {
    coverage: Coverage,
    deferred: Section,
    unknown: Section,
    unsupported: Section,
}

#[derive(Serialize)]
struct Report {
    source: &'static str,
    sessions_scanned: usize,
    since_days: u64,
    #[serde(flatten)]
    coverage: Coverage,
    deferred: Vec<Row>,
    unknown: Vec<Row>,
    unsupported: Vec<Row>,
}

// Skips compound commands because one Bash tool_result cannot accurately attribute observed bytes or filter coverage to individual commands.
fn compound(command: &str) -> bool {
    tokenize_with_newlines(command).iter().any(|t| {
        matches!(
            t.kind,
            TokenKind::Operator | TokenKind::Pipe(_) | TokenKind::Shellism
        )
    })
}

impl Scan {
    fn observe(&mut self, call: &ExtractedCommand, outcome: Option<HookOutcome>) {
        self.coverage.calls += 1;
        self.coverage.matched_decisions += usize::from(outcome.is_some());
        let command = call.command.trim();
        if compound(command) {
            self.coverage.compound_calls += 1;
            return;
        }
        if outcome.is_some_and(|d| d != HookOutcome::Defer) || cmd_has_rtk_disabled_prefix(command)
        {
            return;
        }
        self.classify(command, outcome, call.output_len);
    }

    // Keeps unknown hook results unknown because today's hook state cannot prove whether a hook was active or identically configured during historical sessions.
    fn classify(&mut self, command: &str, outcome: Option<HookOutcome>, bytes: Option<usize>) {
        let section = match classify_command(command) {
            Classification::Ignored => return,
            Classification::Supported {
                status: RtkStatus::Existing,
                ..
            } => match outcome {
                Some(HookOutcome::Defer) => &mut self.deferred,
                _ => &mut self.unknown,
            },
            _ => &mut self.unsupported,
        };
        let (_, executable) = split_env_prefix(command);
        if let Some(word) = tokenize_with_newlines(executable).first() {
            let word = resolve_word_text(&word.value);
            if let Some(name) = word.rsplit(['/', '\\']).next()
                && name != "rtk"
                && !name.is_empty()
                && !name.chars().any(char::is_control)
            {
                section.record(name, bytes);
            }
        }
    }

    fn read(&mut self, path: &std::path::Path) -> Vec<ExtractedCommand> {
        ClaudeProvider.extract_commands(path).unwrap_or_else(|_| {
            self.coverage.skipped_sessions += 1;
            Vec::new()
        })
    }

    fn finish(self, sessions_scanned: usize, since_days: u64, limit: usize) -> Report {
        Report {
            source: "claude-code",
            sessions_scanned,
            since_days,
            coverage: self.coverage,
            deferred: self.deferred.ranked(limit),
            unknown: self.unknown.ranked(limit),
            unsupported: self.unsupported.ranked(limit),
        }
    }
}

fn print_section(title: &str, rows: &[Row]) {
    if rows.is_empty() {
        return;
    }
    println!("\n{title}");
    println!("COMMAND                     CALLS        BYTES   MISSING");
    for row in rows {
        let bytes = row
            .totals
            .output_bytes
            .map_or_else(|| "-".to_owned(), |n| n.to_string());
        println!(
            "{:<24} {:>8} {:>12} {:>9}",
            row.command, row.totals.calls, bytes, row.totals.missing
        );
    }
}

fn print_text(report: &Report) {
    let sessions = report.sessions_scanned;
    let Coverage {
        calls,
        matched_decisions: matched,
        compound_calls: compound,
        ..
    } = report.coverage;
    if sessions == 0 {
        println!("No Claude Code sessions found for the selected scope and time range.");
        return;
    }
    println!(
        "RTK Misses ({sessions} Claude Code sessions, {calls} Bash calls, {matched} hook decisions matched by id, {compound} excluded compound calls)"
    );
    if report.deferred.is_empty() && report.unknown.is_empty() && report.unsupported.is_empty() {
        println!("No matching commands");
    }
    print_section(
        "Observed Defer on supported commands (execution not confirmed)",
        &report.deferred,
    );
    print_section(
        "Supported commands without matching historical hook evidence",
        &report.unknown,
    );
    print_section(
        "Commands without a currently supported filter",
        &report.unsupported,
    );
    println!(
        "\nObserved bytes measure UTF-8 text in Claude Code tool results only, with no estimates."
    );
}

pub(crate) fn run(
    project: Option<&str>,
    all: bool,
    since_days: u64,
    limit: usize,
    format: &str,
    verbose: u8,
) -> Result<()> {
    anyhow::ensure!(
        matches!(format, "text" | "json"),
        "Unsupported output format. Only text and json are supported."
    );
    let (_, sessions) = super::project_sessions(project, all, since_days, verbose)?;
    let cutoff = crate::core::utils::days_ago_cutoff(since_days);
    let decisions = Tracker::new()
        .and_then(|t| t.hook_decisions_since(cutoff))
        .unwrap_or_else(|e| {
            eprintln!("rtk: Failed to read hook decisions ({e}), continuing with unknown history");
            Default::default()
        });
    let mut scan = Scan::default();
    for path in &sessions {
        for call in scan.read(path) {
            scan.observe(&call, decisions.get(&call.tool_use_id).map(|r| r.decision));
        }
    }
    let report = scan.finish(sessions.len(), since_days, limit);
    if format == "json" {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_text(&report);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_session_is_counted_separately() {
        let temp = tempfile::tempdir().unwrap();
        let mut scan = Scan::default();
        assert!(scan.read(&temp.path().join("gone.jsonl")).is_empty());
        let report = scan.finish(1, 30, 15);
        assert_eq!(report.coverage.skipped_sessions, 1);
        assert_eq!(report.coverage.calls, 0);
    }
}
