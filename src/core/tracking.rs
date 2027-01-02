//! Token savings tracking and analytics system.
//!
//! This module provides comprehensive tracking of RTK command executions,
//! recording token savings, execution times, and providing aggregation APIs
//! for daily/weekly/monthly statistics.
//!
//! # Architecture
//!
//! - Storage: SQLite database (~/.local/share/rtk/tracking.db)
//! - Retention: automatic cleanup after `tracking.history_days` (default 90)
//! - Metrics: Input/output tokens, savings %, execution time
//!
//! # Quick Start
//!
//! ```no_run
//! use rtk::tracking::{TimedExecution, Tracker};
//!
//! // Track a command execution
//! let timer = TimedExecution::start();
//! let input = "raw output";
//! let output = "filtered output";
//! timer.track("ls -la", "rtk ls", input, output);
//!
//! // Query statistics
//! let tracker = Tracker::new().unwrap();
//! let summary = tracker.get_summary().unwrap();
//! println!("Saved {} tokens", summary.total_saved);
//! ```
//!
//! See [docs/tracking.md](../docs/tracking.md) for full documentation.

use crate::core::db::{self, DbKind, Migration, MigrationMode, Schema, Version};
use crate::core::shell::{quote_program, quote_word};
use crate::core::user_dirs;
use crate::core::user_env;
// The shared shell lexer lives in `discover`.
use crate::discover::lexer::shell_split;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Instant;

// ── Project path helpers ── // added: project-scoped tracking support

/// Get the canonical project path string for the current working directory.
pub(crate) fn current_project_path_string() -> String {
    user_dirs::current_dir()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Build SQL filter params for project-scoped queries.
/// Returns (exact_match, glob_prefix) for WHERE clause.
/// Uses GLOB instead of LIKE to avoid `_` and `%` in paths acting as wildcards. // changed: GLOB
fn project_filter_params(project_path: Option<&str>) -> (Option<String>, Option<String>) {
    match project_path {
        Some(p) => (
            Some(p.to_string()),
            Some(format!("{}{}*", p, std::path::MAIN_SEPARATOR)), // changed: GLOB pattern with * wildcard
        ),
        None => (None, None),
    }
}

use super::constants::{DEFAULT_HISTORY_DAYS, HISTORY_DB};

/// Main tracking interface for recording and querying command history.
///
/// Manages SQLite database connection and provides methods for:
/// - Recording command executions with token counts and timing
/// - Querying aggregated statistics (summary, daily, weekly, monthly)
/// - Retrieving recent command history
///
/// # Database Location
///
/// - Linux: `~/.local/share/rtk/tracking.db`
/// - macOS: `~/Library/Application Support/rtk/tracking.db`
/// - Windows: `%APPDATA%\rtk\tracking.db`
///
/// # Examples
///
/// ```no_run
/// use rtk::tracking::Tracker;
///
/// let tracker = Tracker::new()?;
/// tracker.record("ls -la", "rtk ls", 1000, 200, 50)?;
///
/// let summary = tracker.get_summary()?;
/// println!("Total saved: {} tokens", summary.total_saved);
/// # Ok::<(), anyhow::Error>(())
/// ```
pub struct Tracker {
    conn: Db,
    /// Retention window in days, resolved once at construction. `cleanup_old` runs on
    /// every record, so this must not re-read the config file per call.
    history_days: i64,
}

/// The tracking connection, plus why its schema is behind this build's when a
/// migration failed on open.
///
/// `prepare`, `execute`, `execute_batch` and `query_row` are where a missing table
/// or column surfaces; on a database that is behind they append
/// [`Schema::not_upgraded`] to that error and change nothing else. There is no
/// `Deref` to `Connection`, so any other connection method fails to compile
/// instead of skipping the note; `conn` is the raw connection where one is needed.
struct Db {
    conn: Connection,
    behind: Option<String>,
}

impl Db {
    fn annotate(&self, err: rusqlite::Error) -> anyhow::Error {
        SCHEMA.explain_missing(err.into(), self.behind.as_deref())
    }

    fn prepare(&self, sql: &str) -> Result<rusqlite::Statement<'_>> {
        self.conn.prepare(sql).map_err(|e| self.annotate(e))
    }

    fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> Result<usize> {
        self.conn.execute(sql, params).map_err(|e| self.annotate(e))
    }

    fn execute_batch(&self, sql: &str) -> Result<()> {
        self.conn.execute_batch(sql).map_err(|e| self.annotate(e))
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    {
        self.conn
            .query_row(sql, params, f)
            .map_err(|e| self.annotate(e))
    }
}

/// Warn the user when a write fails because a table is missing.
///
/// `Tracker::new()` applies only the steps above the database's stamp, so a
/// table dropped or corrupted out-of-band (manual `sqlite3` surgery, disk issue,
/// partial restore) after its step was stamped stays missing until `rtk init`
/// re-applies every step. Point the user at that fix instead of failing
/// silently. On a database that is behind, the table is missing because its step
/// failed, which `rtk init` would repeat, so nothing is said.
fn warn_if_missing_table(context: &str, err: &anyhow::Error) {
    if db::missing_table(err).is_some() {
        eprintln!("{}", SCHEMA.repair_hint(&format!("{context}: {err}")));
    }
}

/// Individual command record from tracking history.
///
/// Contains timestamp, command name, and savings metrics for a single execution.
#[derive(Debug)]
pub struct CommandRecord {
    /// UTC timestamp when command was executed
    pub timestamp: DateTime<Utc>,
    /// RTK command that was executed (e.g., "rtk ls")
    pub rtk_cmd: String,
    /// Number of tokens saved (input - output)
    pub saved_tokens: i64,
    /// Savings percentage ((saved / input) * 100)
    pub savings_pct: f64,
}

/// A bounded JSON export row. IDs are nullable for pre-migration history and
/// when entropy was unavailable. These IDs stay local.
#[derive(Debug, Serialize)]
pub struct InvocationRecord {
    pub id: i64,
    pub timestamp: String,
    pub invocation_id: Option<String>,
    pub rtk_cmd: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub saved_tokens: i64,
}

#[derive(Debug, Serialize)]
pub struct RecallEventRecord {
    pub event_id: String,
    pub timestamp: String,
    pub invoking_id: Option<String>,
    pub source_invocation_id: Option<String>,
    pub source_capture_id: Option<String>,
    pub emitted_bytes: i64,
    pub output_tokens: i64,
}

/// Observed output events within retained history, grouped by their own event
/// dates. This is not a complete agent-session, source-capture or billing metric.
#[derive(Debug, Serialize)]
pub struct OutputAccounting {
    pub scope: &'static str,
    pub retention_days: i64,
    pub measurement_complete: bool,
    pub initial_input_tokens: i64,
    pub initial_output_tokens: i64,
    pub retrieved_output_tokens: i64,
    pub initial_oversized_excluded: i64,
    pub recall_events: i64,
    pub unattributed_recall_events: i64,
    pub commands_without_invocation_id: i64,
}

/// The real outcome a PreToolUse hook reached for one Bash call.
///
/// Shared by both ends of the `hook_decisions` log: `hooks::hook_cmd` writes it at
/// the moment the hook actually runs, and `discover` reads it back to know whether
/// a historical command was truly covered. `Display`/`FromStr` are the only
/// string boundary — everywhere else this stays a typed enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookOutcome {
    /// Rewritten and auto-allowed.
    Allow,
    /// Rewritten, but Claude Code still prompts the user.
    Ask,
    /// A deny rule matched — the hook never rewrites, defers to native deny handling.
    Deny,
    /// An unattestable construct (substitution, etc.) — the hook defers, no rewrite.
    Defer,
}

impl HookOutcome {
    /// Whether this outcome means the command was actually routed through RTK.
    pub fn is_covered(self) -> bool {
        matches!(self, HookOutcome::Allow | HookOutcome::Ask)
    }

    /// The `'static` string this variant serializes to in the `hook_decisions`
    /// table. Exists so `record_hook_decision` can bind it directly as a param
    /// (rusqlite accepts `&str`) instead of heap-allocating via `.to_string()` on
    /// every single hook invocation for what's always one of four literals.
    fn as_str(self) -> &'static str {
        match self {
            HookOutcome::Allow => "allow",
            HookOutcome::Ask => "ask",
            HookOutcome::Deny => "deny",
            HookOutcome::Defer => "defer",
        }
    }
}

impl std::fmt::Display for HookOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for HookOutcome {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "allow" => Ok(HookOutcome::Allow),
            "ask" => Ok(HookOutcome::Ask),
            "deny" => Ok(HookOutcome::Deny),
            "defer" => Ok(HookOutcome::Defer),
            _ => Err(()),
        }
    }
}

/// A single PreToolUse hook decision, logged at the moment the hook actually ran.
///
/// Keyed by `tool_use_id` so it can be joined 1:1 against the same id Claude Code
/// stores on the transcript's `tool_use`/`tool_result` blocks — giving `rtk discover`
/// ground truth about historical hook coverage instead of re-deriving a guess from
/// today's hook-install state and registry.
///
/// Only carries what `discover` actually consumes (the decision). The
/// `hook_decisions` table itself also stores `timestamp`/`raw_cmd`/`rewritten_cmd`/
/// `rtk_version` for direct inspection (`sqlite3 tracking.db`), but nothing in Rust
/// reads those back today — add fields here if/when something does.
#[derive(Debug, Clone, Copy)]
pub struct HookDecisionRecord {
    pub decision: HookOutcome,
}

/// Aggregated statistics across all recorded commands.
#[derive(Debug)]
pub struct AttributionRow {
    pub name: String,
    pub calls: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

impl AttributionRow {
    pub fn saved(&self) -> i64 {
        self.tokens_in - self.tokens_out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributionEntry {
    pub site: String,
    pub kind: String,
    pub name: String,
    pub calls: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolUsage {
    pub tool: String,
    pub calls: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub exec_ms: i64,
}

/// Separator for the composite `kind = "pipeline-slice"` attribution name:
/// U+001F cannot appear in a pipeline name typed in a TOML file, so joining
/// pipeline and subject with it stays unambiguous.
pub const PIPELINE_SLICE_SEP: char = '\u{1f}';

#[cfg(feature = "engine")]
/// `"{pipeline}\u{1f}{subject}"` — one attribution row per pipeline per
/// slice of tool output (shell, read, search, web, ...).
pub fn pipeline_slice_key(pipeline: &str, subject: &str) -> String {
    format!("{pipeline}{PIPELINE_SLICE_SEP}{subject}")
}

/// Split a `pipeline-slice` row name back into (pipeline, subject); `None`
/// for a name that never came from [`pipeline_slice_key`].
pub fn split_pipeline_slice(name: &str) -> Option<(&str, &str)> {
    name.split_once(PIPELINE_SLICE_SEP)
}

///
/// Provides overall metrics and breakdowns by command and by day.
/// Returned by [`Tracker::get_summary`].
#[derive(Debug)]
pub struct GainSummary {
    /// Total number of commands recorded
    pub total_commands: usize,
    /// Total input tokens across all commands
    pub total_input: usize,
    /// Total output tokens across all commands
    pub total_output: usize,
    /// Total tokens saved (input - output)
    pub total_saved: i64,
    /// Average savings percentage across all commands
    pub avg_savings_pct: f64,
    /// Total execution time of the timed commands (milliseconds); see [`DayStats::timed_commands`]
    pub total_time_ms: u64,
    /// Average execution time per timed command (milliseconds)
    pub avg_time_ms: u64,
    /// Selected commands: (cmd, count, saved, weighted_rate, avg_time_ms)
    pub by_command: Vec<CommandStats>,
    /// Last 30 days of activity: (date, saved_tokens)
    pub by_day: Vec<(String, i64)>,
    /// Rows left out of the totals above: input over [`HEADLINE_INPUT_CAP_TOKENS`]
    pub oversized_excluded: usize,
}

/// Daily statistics for token savings and execution metrics.
///
/// Serializable to JSON for export via `rtk gain --daily --format json`.
///
/// # JSON Schema
///
/// ```json
/// {
///   "date": "2026-02-03",
///   "commands": 42,
///   "input_tokens": 15420,
///   "output_tokens": 3842,
///   "saved_tokens": 11578,
///   "savings_pct": 75.08,
///   "total_time_ms": 8450,
///   "avg_time_ms": 201
/// }
/// ```
#[derive(Debug, Serialize)]
pub struct DayStats {
    /// ISO date (YYYY-MM-DD)
    pub date: String,
    /// Number of commands executed this day
    pub commands: usize,
    /// Total input tokens for this day
    pub input_tokens: usize,
    /// Total output tokens for this day
    pub output_tokens: usize,
    /// Total tokens saved this day
    pub saved_tokens: i64,
    /// Savings percentage for this day
    pub savings_pct: f64,
    /// Total execution time of this day's timed commands (milliseconds)
    pub total_time_ms: u64,
    /// Average execution time per timed command (milliseconds)
    pub avg_time_ms: u64,
    /// Commands whose execution time counts toward `total_time_ms`, as `is_timed_command`
    /// decides from the stored label: filtered commands count, including filters that produced
    /// zero output. Rows labelled passthrough (`rtk:passthrough …` or the legacy
    /// `rtk … (passthrough)`), fallback, bypass or proxy do not, because their duration is the
    /// wrapped process's lifetime, which can be a whole interactive TUI session (#4003).
    /// Not exported: CSV/JSON keep their schema.
    #[serde(skip)]
    pub timed_commands: usize,
}

/// Weekly statistics for token savings and execution metrics.
///
/// Serializable to JSON for export via `rtk gain --weekly --format json`.
/// Weeks run from Monday through Sunday.
#[derive(Debug, Serialize)]
pub struct WeekStats {
    /// Monday's date (YYYY-MM-DD)
    pub week_start: String,
    /// Sunday's date (YYYY-MM-DD)
    pub week_end: String,
    /// Number of commands executed this week
    pub commands: usize,
    /// Total input tokens for this week
    pub input_tokens: usize,
    /// Total output tokens for this week
    pub output_tokens: usize,
    /// Total tokens saved this week
    pub saved_tokens: i64,
    /// Savings percentage for this week
    pub savings_pct: f64,
    /// Total execution time of this week's timed commands (milliseconds)
    pub total_time_ms: u64,
    /// Average execution time per timed command (milliseconds)
    pub avg_time_ms: u64,
    /// Commands whose execution time counts toward `total_time_ms`; see [`DayStats::timed_commands`]
    #[serde(skip)]
    pub timed_commands: usize,
}

/// Monthly statistics for token savings and execution metrics.
///
/// Serializable to JSON for export via `rtk gain --monthly --format json`.
#[derive(Debug, Serialize)]
pub struct MonthStats {
    /// Month identifier (YYYY-MM)
    pub month: String,
    /// Number of commands executed this month
    pub commands: usize,
    /// Total input tokens for this month
    pub input_tokens: usize,
    /// Total output tokens for this month
    pub output_tokens: usize,
    /// Total tokens saved this month
    pub saved_tokens: i64,
    /// Savings percentage for this month
    pub savings_pct: f64,
    /// Total execution time of this month's timed commands (milliseconds)
    pub total_time_ms: u64,
    /// Average execution time per timed command (milliseconds)
    pub avg_time_ms: u64,
    /// Commands whose execution time counts toward `total_time_ms`; see [`DayStats::timed_commands`]
    #[serde(skip)]
    pub timed_commands: usize,
}

/// Type alias for command statistics tuple: (command, count, saved_tokens, weighted_savings_rate, avg_time_ms)
///
/// # Warning
/// The 4th field is a **weighted** savings rate: `SUM(saved_tokens) / SUM(input_tokens) * 100.0`,
/// guarded so that a group whose every row has zero input reports 0.0 rather than NULL.
/// Do NOT aggregate this column with `AVG()` — that would produce an unweighted mean that
/// under-weights high-volume commands. Always recompute it as
/// `CASE WHEN SUM(input_tokens) > 0 THEN SUM(saved_tokens) / SUM(input_tokens) * 100.0 ELSE 0.0 END`
/// instead. Both saved tokens and the weighted rate retain negative net savings.
pub type CommandStats = (String, usize, i64, f64, u64);

/// Metric used to rank command groups.
#[derive(Debug, Default, Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum CommandSort {
    #[default]
    Saved,
    Count,
    Ratio,
}

/// Selection for the By Command table only; summary totals retain their scope.
#[derive(Debug)]
pub struct CommandQuery {
    pub sort: CommandSort,
    pub reverse: bool,
    /// Maximum groups to return; zero removes the limit.
    pub limit: usize,
    /// Case-sensitive literal substring to include in the full recorded name.
    pub filter: Option<String>,
    /// Case-sensitive literal substring to exclude from the full recorded name.
    pub exclude: Option<String>,
}

impl CommandQuery {
    pub fn is_default(&self) -> bool {
        self.sort == CommandSort::Saved
            && !self.reverse
            && self.limit == 10
            && self.filter.is_none()
            && self.exclude.is_none()
    }
}

impl Default for CommandQuery {
    fn default() -> Self {
        Self {
            sort: CommandSort::Saved,
            reverse: false,
            limit: 10,
            filter: None,
            exclude: None,
        }
    }
}

/// Whether a stored row's elapsed time belongs to a filtered command run or to the lifetime of
/// an unfiltered child process. A filtered `rtk <command>` label is timed even with zero input,
/// since a real filter can produce no output.
pub(crate) fn is_timed_command(rtk_cmd: &str) -> bool {
    !(is_legacy_passthrough_command(rtk_cmd)
        || rtk_cmd == "rtk:passthrough"
        || rtk_cmd.starts_with("rtk:passthrough ")
        || rtk_cmd.starts_with("rtk fallback:")
        || rtk_cmd == "rtk bypass"
        || rtk_cmd.starts_with("rtk bypass ")
        || rtk_cmd == "rtk proxy"
        || rtk_cmd.starts_with("rtk proxy "))
}

/// Releases up to v0.51.0 labelled passthrough rows `rtk <command> (passthrough)`. Similar text
/// inside a label or with different casing is timed.
fn is_legacy_passthrough_command(rtk_cmd: &str) -> bool {
    rtk_cmd.starts_with("rtk ") && rtk_cmd.ends_with(" (passthrough)")
}

/// SQL equivalent of [`is_timed_command`] for aggregate queries.
fn timing_sql(column: &str) -> String {
    format!(
        "CASE WHEN {column} = 'rtk:passthrough' \
                OR {column} GLOB 'rtk:passthrough *' \
                OR {column} GLOB 'rtk fallback:*' \
                OR {column} = 'rtk (passthrough)' \
                OR {column} GLOB 'rtk * (passthrough)' \
                OR {column} = 'rtk bypass' \
                OR {column} GLOB 'rtk bypass *' \
                OR {column} = 'rtk proxy' \
                OR {column} GLOB 'rtk proxy *' THEN 0 ELSE 1 END"
    )
}

/// Mean execution time over the timed commands only (see [`DayStats::timed_commands`]).
pub fn average_time_ms(total_time_ms: u64, timed_commands: usize) -> u64 {
    if timed_commands > 0 {
        total_time_ms / timed_commands as u64
    } else {
        0
    }
}

/// Tracking-DB schema versions, stored in the SQLite `user_version` pragma. Each
/// variant names the schema change it introduced.
///
/// A new schema change is a new variant directly above `Next` with the next
/// value, its step appended to `MIGRATIONS`, and a test upgrading a database
/// stamped at the previous variant. Released values never change. The rules
/// every step follows are on `db::Schema::steps`.
#[derive(Clone, Copy, Debug)]
enum SchemaVersion {
    /// `commands`, `parse_failures` and `hook_decisions`, with their indexes.
    Initial = 1,
    /// `classifier_cache` and `engine_attribution`, written by the pipeline engine.
    EngineTables = 2,
    /// `Initial` again, with every error reported: releases that stamped 1 or 2
    /// discarded some of its statement errors and stamped the database anyway.
    InitialRecheck = 3,
    /// Invocation IDs on command rows and measured recall output.
    RecallAccounting = 4,
    /// `parse_failures.project_path` and its index, so a failure is tied to the project it happened in.
    ParseFailuresProject = 5,
    // New schema changes go directly above this line.
    Next,
}

/// Current tracking-DB schema version: the newest `SchemaVersion` variant, the
/// stamp of a fully migrated database.
const SCHEMA_VERSION: i64 = SchemaVersion::Next as i64 - 1;

impl Version for SchemaVersion {
    fn number(self) -> i64 {
        self as i64
    }
}

/// Ceiling on a row's `input_tokens` for rate-bearing aggregates (the gain
/// headline and the daily/weekly/monthly tables). 7,500 DB tokens is exactly
/// 30,000 chars at the bytes/4 estimate — Claude Code's default Bash output
/// limit (BASH_MAX_OUTPUT_LENGTH), i.e. the most the agent would have
/// ingested without rtk. Rows above it claim savings against bytes the agent
/// would never have seen; they stay in the diagnostic listings and are
/// counted in `GainSummary::oversized_excluded`.
pub const HEADLINE_INPUT_CAP_TOKENS: usize = 7_500;

/// One step per `SchemaVersion`, in order: step `i` brings a database to
/// version `i + 1`.
const MIGRATIONS: &[(SchemaVersion, Migration)] = &[
    (SchemaVersion::Initial, migrate_initial),
    (SchemaVersion::EngineTables, migrate_engine_tables),
    (SchemaVersion::InitialRecheck, migrate_initial),
    (SchemaVersion::RecallAccounting, migrate_recall_accounting),
    (
        SchemaVersion::ParseFailuresProject,
        migrate_parse_failures_project,
    ),
];

const _: () = {
    let mut i = 0;
    while i < MIGRATIONS.len() {
        assert!(
            MIGRATIONS[i].0 as i64 == i as i64 + 1,
            "MIGRATIONS must list every SchemaVersion once, in order"
        );
        i += 1;
    }
    assert!(MIGRATIONS.len() as i64 == SCHEMA_VERSION);
    assert!((SCHEMA.kind as usize) < DbKind::Next as usize);
};

/// Releases before `DbKind::Tracking.application_id()` never tagged their files, so an untagged
/// file is accepted at any stamp.
const SCHEMA: Schema<SchemaVersion> = Schema {
    kind: DbKind::Tracking,
    owns_untagged_stamps: true,
    steps: MIGRATIONS,
};

/// Migrates a connection the caller opened itself, as `db::open_and_migrate`
/// does the file's.
fn run_schema_migrations(conn: &Connection, mode: MigrationMode) -> Result<()> {
    db::apply_migrations(conn, &SCHEMA, mode)
}

/// Backs both `Initial` and `InitialRecheck`: like every released step, it
/// never changes the schema it produces.
fn migrate_initial(conn: &Connection) -> Result<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS commands (
            id INTEGER PRIMARY KEY,
            timestamp TEXT NOT NULL,
            original_cmd TEXT NOT NULL,
            rtk_cmd TEXT NOT NULL,
            input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            saved_tokens INTEGER NOT NULL,
            savings_pct REAL NOT NULL
        )",
        [],
    )
    .context("Failed to create the commands table")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_timestamp ON commands(timestamp)",
        [],
    )
    .context("Failed to index commands by timestamp")?;
    db::add_column_if_missing(conn, "commands", "exec_time_ms", "INTEGER DEFAULT 0")?;
    db::add_column_if_missing(conn, "commands", "project_path", "TEXT DEFAULT ''")?;
    // Rows written before `project_path` had a default hold NULL.
    conn.execute(
        "UPDATE commands SET project_path = '' WHERE project_path IS NULL",
        [],
    )
    .context("Failed to backfill commands.project_path")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_project_path_timestamp ON commands(project_path, timestamp)",
        [],
    )
    .context("Failed to index commands by project")?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS parse_failures (
            id INTEGER PRIMARY KEY,
            timestamp TEXT NOT NULL,
            raw_command TEXT NOT NULL,
            error_message TEXT NOT NULL,
            fallback_succeeded INTEGER NOT NULL DEFAULT 0
        )",
        [],
    )
    .context("Failed to create the parse_failures table")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_pf_timestamp ON parse_failures(timestamp)",
        [],
    )
    .context("Failed to index parse_failures by timestamp")?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS hook_decisions (
            id INTEGER PRIMARY KEY,
            timestamp TEXT NOT NULL,
            session_id TEXT NOT NULL,
            tool_use_id TEXT NOT NULL,
            project_path TEXT DEFAULT '',
            raw_cmd TEXT NOT NULL,
            decision TEXT NOT NULL,
            rewritten_cmd TEXT,
            rtk_version TEXT NOT NULL
        )",
        [],
    )
    .context("Failed to create the hook_decisions table")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_hook_decisions_tool_use_id ON hook_decisions(tool_use_id)",
        [],
    )
    .context("Failed to index hook_decisions by tool_use_id")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_hook_decisions_timestamp ON hook_decisions(timestamp)",
        [],
    )
    .context("Failed to index hook_decisions by timestamp")?;

    Ok(())
}

/// Records which project a parse failure happened in. Without it a failure can only be
/// joined to other telemetry by bare timestamp, which is ambiguous when sessions run
/// concurrently. Existing rows take the column default (`''`).
fn migrate_parse_failures_project(conn: &Connection) -> Result<()> {
    db::add_column_if_missing(conn, "parse_failures", "project_path", "TEXT DEFAULT ''")?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_pf_project_path_timestamp ON parse_failures(project_path, timestamp)",
        [],
    )
    .context("Failed to index parse_failures by project")?;
    Ok(())
}

fn migrate_engine_tables(conn: &Connection) -> Result<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS classifier_cache (
            key TEXT PRIMARY KEY,
            answer TEXT NOT NULL,
            ts TEXT NOT NULL
        )",
        [],
    )
    .context("Failed to create the classifier_cache table")?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS engine_attribution (
            day TEXT NOT NULL,
            site TEXT NOT NULL,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            calls INTEGER NOT NULL DEFAULT 0,
            tokens_in INTEGER NOT NULL DEFAULT 0,
            tokens_out INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (day, site, kind, name)
        )",
        [],
    )
    .context("Failed to create the engine_attribution table")?;

    Ok(())
}

fn migrate_recall_accounting(conn: &Connection) -> Result<()> {
    db::add_column_if_missing(conn, "commands", "invocation_id", "TEXT")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS recall_events (
             event_id TEXT PRIMARY KEY,
             timestamp TEXT NOT NULL,
             project_path TEXT NOT NULL DEFAULT '',
             invoking_id TEXT,
             source_invocation_id TEXT,
             source_capture_id TEXT,
             emitted_bytes INTEGER NOT NULL,
             output_tokens INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_recall_events_timestamp ON recall_events(timestamp);
         CREATE INDEX IF NOT EXISTS idx_recall_events_project ON recall_events(project_path, timestamp);"
    )?;
    Ok(())
}

/// Pure core of `Tracker::maybe_cleanup_hook_decisions`'s sampling decision.
///
/// Hashes `key` (the call's `tool_use_id`, always distinct per hook invocation)
/// rather than reading the wall clock: a nanosecond-based sample (an earlier
/// version of this used `Utc::now().timestamp_subsec_nanos() % rate`) silently
/// breaks on any clock source whose resolution isn't fine enough to hit every
/// residue mod `rate` — e.g. a coarse virtualized/Windows timer ticking in
/// large, evenly-divisible steps could make the check fire on nearly 100% of
/// calls (defeating the sampling entirely) or effectively 0% (undoing the
/// backstop against unbounded growth), depending on the tick size, with no
/// visible symptom short of profiling. Doesn't need to be cryptographically
/// random, just cheap and evenly distributed across calls — `DefaultHasher`
/// over an already-unique string avoids pulling in a `rand` dependency just for
/// a sampling backstop.
fn should_sample_cleanup(key: &str, rate: u32) -> bool {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish().is_multiple_of(rate as u64)
}

const META_SITE: &str = "cli";
const META_KIND: &str = "meta";
pub const WORKER_SPEND_KIND: &str = "worker-spend";

/// Tools that route by a subcommand of their own, so the word after them is still RTK's
/// routing rather than something the user typed.
///
/// A tool that gains subcommands belongs here too, or its label stops at the tool name.
const SUBCOMMAND_ROUTERS: &[&str] = &[
    "artisan",
    "aws",
    "bun",
    "cargo",
    "deno",
    "docker",
    "dotnet",
    "gh",
    "git",
    "glab",
    "go",
    "gradlew",
    "gt",
    "helm",
    "jest",
    "kubectl",
    "mvn",
    "next",
    "ng",
    "nix",
    "npm",
    "php",
    "pip",
    "playwright",
    "phpstan",
    "pnpm",
    "prisma",
    "pulumi",
    "pytest",
    "rake",
    "rspec",
    "rubocop",
    "ruff",
    "sbt",
    "swift",
    "systemctl",
    "terraform",
    "uv",
    "vitest",
    "yarn",
];

/// A word shaped like a subcommand rather than an operand: no path separator, no `=`, no
/// quote, no `..`, and not a flag.
///
/// Lowercase first, so a revision like `HEAD~3..HEAD` is not mistaken for one, but mixed case
/// after it -- real subcommands are spelled `testOnly` (sbt) and `testOnly` is not the only
/// one. A `:` is allowed for a Maven-style goal.
static SUBCOMMAND_WORD: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[a-z][A-Za-z0-9:_-]*$").unwrap());

/// The command label telemetry reports, built only from the words RTK itself chose.
///
/// `rtk_cmd` is RTK's own field, but most of what it holds is the user's command line --
/// `rtk ls /usr/bin`, `rtk curl https://…`, `rtk:toml jq -r '<program>' <path>`. A fixed
/// three-word prefix put all of those in the payload; `top_passthrough` had the same leak and
/// was fixed by grouping on the tool alone.
///
/// Two words, because the first is always `rtk` (or `rtk:toml`) and carries nothing on its
/// own. A third only for a tool that routes by its own subcommand, so `rtk git log` stays
/// apart from `rtk git status`, and only when that word is shaped like a subcommand. The tool
/// is taken as a basename, so `./gradlew` and `gradlew` are one label and no path survives.
fn command_label(rtk_cmd: &str) -> String {
    let words = stored_words(rtk_cmd);
    let Some(prefix) = words.first() else {
        return String::new();
    };
    let Some(tool) = words.get(1).map(|word| tool_name(word)) else {
        return prefix.clone();
    };
    let subcommand = words
        .get(2)
        .filter(|word| SUBCOMMAND_ROUTERS.contains(&tool) && SUBCOMMAND_WORD.is_match(word));
    match subcommand {
        Some(subcommand) => format!("{prefix} {tool} {subcommand}"),
        None => format!("{prefix} {tool}"),
    }
}

/// The last component of a program word, on either path separator, so neither
/// `/home/alice/bin/make` nor `C:\Users\Jane Doe\bin\make.exe` leaves a path behind.
fn tool_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

/// The words of a stored command, read back with the project lexer so the quoting
/// [`display_args`](crate::core::shell::display_args) adds is undone.
///
/// A row that is not spelled the way [`quote_word`] writes it is split on whitespace
/// instead, so a stray `'` cannot pull the arguments into the program word and an
/// unquoted Windows path keeps its `\`.
fn stored_words(cmd: &str) -> Vec<String> {
    // `quote_word` writes no `'` outside its quoting, so a row without one is its
    // whitespace split, and the lexer has nothing to undo.
    if !cmd.contains('\'') {
        return cmd.split_whitespace().map(str::to_owned).collect();
    }
    let words = shell_split(cmd);
    if spelled_as_written(&words, cmd) {
        return words;
    }
    cmd.split_whitespace().map(str::to_owned).collect()
}

/// SQL for a grouping key on `column`: its first word, or the whole value when it
/// starts with a quote, for [`key_word`] to read with the quotes removed.
fn first_word_key_sql(column: &str) -> String {
    format!(
        "CASE WHEN SUBSTR({column}, 1, 1) IN ('''', '\"') THEN {column}
              ELSE TRIM(SUBSTR({column}, 1, INSTR({column} || ' ', ' ') - 1)) END"
    )
}

const FALLBACK_LABEL: &str = "fallback: ";

fn tracked_program_rest_sql() -> String {
    let rest = "LTRIM(SUBSTR(rtk_cmd, INSTR(rtk_cmd || ' ', ' ')))";
    format!(
        "CASE WHEN SUBSTR({rest}, 1, {len}) = '{FALLBACK_LABEL}'
              THEN LTRIM(SUBSTR({rest}, {next})) ELSE {rest} END",
        len = FALLBACK_LABEL.len(),
        next = FALLBACK_LABEL.len() + 1,
    )
}

/// The word a [`first_word_key_sql`] key stands for.
fn key_word(key: String) -> String {
    if key.starts_with(['\'', '"']) {
        stored_words(&key).into_iter().next().unwrap_or_default()
    } else {
        key
    }
}

/// Where the program word sits in a stored row: after `rtk:toml` or `rtk:passthrough`,
/// after `rtk` and an rtk command that runs a program the user named (`fallback:`,
/// `proxy`, `err`, `test`, `lint`), after `rtk` alone, and first in any other row.
fn program_index(words: &[String]) -> usize {
    match words.first().map(String::as_str) {
        Some("rtk:toml" | "rtk:passthrough") => 1,
        Some("rtk") => match words.get(1).map(String::as_str) {
            Some("fallback:" | "proxy" | "err" | "test" | "lint") => 2,
            _ => 1,
        },
        _ => 0,
    }
}

/// Whether `cmd` is `words` joined by single spaces, each spelled as
/// [`quote_word`] writes it, or as [`quote_program`] writes the program word.
fn spelled_as_written(words: &[String], cmd: &str) -> bool {
    let program = program_index(words);
    let mut rest = cmd;
    for (i, word) in words.iter().enumerate() {
        if i > 0 {
            let Some(after) = rest.strip_prefix(' ') else {
                return false;
            };
            rest = after;
        }
        let spelled = rest.strip_prefix(quote_word(word).as_ref()).or_else(|| {
            (i == program)
                .then(|| rest.strip_prefix(quote_program(word).as_ref()))
                .flatten()
        });
        let Some(after) = spelled else {
            return false;
        };
        rest = after;
    }
    rest.is_empty()
}

impl Tracker {
    /// Create a new tracker instance.
    ///
    /// Opens or creates the SQLite database at the platform-specific location.
    /// Automatically creates the `commands` table if it doesn't exist and runs
    /// any necessary schema migrations.
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Cannot determine database path
    /// - Cannot create parent directories
    /// - Cannot open/create SQLite database
    /// - The file is another database's
    ///
    /// A migration that fails does not fail this: the database is used as it is,
    /// queries that need the schema it lacks say so, and [`Self::not_upgraded`] says
    /// why.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::Tracker;
    ///
    /// let tracker = Tracker::new()?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn new() -> Result<Self> {
        Ok(Self {
            conn: open_and_prepare(MigrationMode::GatedByVersion)?,
            history_days: configured_history_days(),
        })
    }

    /// Create an isolated in-memory tracker for tests.
    ///
    /// Runs the same `run_schema_migrations` the real on-disk path uses, in
    /// `rtk init`'s `Always` mode, rather than hand-duplicating the DDL — a second
    /// copy would silently drift from the real schema the next time a
    /// `SchemaVersion` is added.
    #[cfg(test)]
    pub fn new_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("Failed to open in-memory DB")?;
        run_schema_migrations(&conn, MigrationMode::Always)?;
        Ok(Self {
            conn: Db { conn, behind: None },
            history_days: DEFAULT_HISTORY_DAYS,
        })
    }

    /// What to tell the user when a migration failed on open.
    pub fn not_upgraded(&self) -> Option<String> {
        let why = self.conn.behind.as_ref()?;
        Some(SCHEMA.not_upgraded(why))
    }

    /// Record a command execution with token counts and timing.
    ///
    /// Calculates savings metrics and stores the record in the database.
    /// Automatically cleans up records beyond the configured retention after insertion.
    ///
    /// # Arguments
    ///
    /// - `original_cmd`: The standard command (e.g., "ls -la")
    /// - `rtk_cmd`: The RTK command used (e.g., "rtk ls")
    /// - `input_tokens`: Estimated tokens from standard command output
    /// - `output_tokens`: Actual tokens from RTK output
    /// - `exec_time_ms`: Execution time in milliseconds
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::Tracker;
    ///
    /// let tracker = Tracker::new()?;
    /// tracker.record("ls -la", "rtk ls", 1000, 200, 50)?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn record(
        &self,
        original_cmd: &str,
        rtk_cmd: &str,
        input_tokens: usize,
        output_tokens: usize,
        exec_time_ms: u64,
    ) -> Result<()> {
        // Signed, so a command that emitted MORE than the wrapped command records the
        // truth (a negative saving / negative pct) instead of `saturating_sub` clamping
        // to 0 and reporting a fake "0% — did nothing". SQLite INTEGER/REAL both hold
        // negatives, as do the aggregate readers. Zero input has an undefined savings
        // rate, represented consistently as 0.0 while retaining the signed delta.
        let saved = input_tokens as i64 - output_tokens as i64;
        let pct = if input_tokens > 0 {
            (saved as f64 / input_tokens as f64) * 100.0
        } else {
            0.0
        };

        let project_path = current_project_path_string(); // added: record cwd

        self.conn.execute(
            "INSERT INTO commands (timestamp, original_cmd, rtk_cmd, project_path, input_tokens, output_tokens, saved_tokens, savings_pct, exec_time_ms, invocation_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                Utc::now().to_rfc3339(),
                original_cmd,
                rtk_cmd,
                project_path, // added
                input_tokens as i64,
                output_tokens as i64,
                saved,
                pct,
                exec_time_ms as i64,
                super::invocation::current(),
            ],
        )
        .inspect_err(|e| warn_if_missing_table("record", e))?;

        self.cleanup_old()?;
        Ok(())
    }

    #[cfg(feature = "engine")]
    /// Memoized classifier answer for `key`, if one was recorded.
    pub fn classifier_cache_get(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT answer FROM classifier_cache WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        Ok(match rows.next()? {
            Some(row) => Some(row.get(0)?),
            None => None,
        })
    }

    #[cfg(feature = "engine")]
    /// Record a classifier answer; repeated content classifies once.
    pub fn classifier_cache_put(&self, key: &str, answer: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO classifier_cache (key, answer, ts) VALUES (?1, ?2, ?3)",
            params![key, answer, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    #[cfg(any(feature = "engine", test))]
    pub fn record_attribution(
        &self,
        site: &str,
        kind: &str,
        name: &str,
        tokens_in: usize,
        tokens_out: usize,
    ) -> Result<()> {
        self.upsert_attribution(site, kind, name, tokens_in, tokens_out)
            .inspect_err(|e| warn_if_missing_table("record_attribution", e))
    }

    fn upsert_attribution(
        &self,
        site: &str,
        kind: &str,
        name: &str,
        tokens_in: usize,
        tokens_out: usize,
    ) -> Result<()> {
        let day = Utc::now().format("%Y-%m-%d").to_string();
        self.conn.execute(
            "INSERT INTO engine_attribution (day, site, kind, name, calls, tokens_in, tokens_out)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)
                 ON CONFLICT(day, site, kind, name) DO UPDATE SET
                   calls = calls + 1,
                   tokens_in = tokens_in + excluded.tokens_in,
                   tokens_out = tokens_out + excluded.tokens_out",
            params![day, site, kind, name, tokens_in as i64, tokens_out as i64],
        )?;
        Ok(())
    }

    pub fn record_meta_use(&self, name: &str) -> Result<()> {
        self.upsert_attribution(META_SITE, META_KIND, name, 0, 0)
    }

    pub fn meta_use_count(&self, name: &str) -> Result<i64> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE(SUM(calls), 0) FROM engine_attribution
             WHERE site = ?1 AND kind = ?2 AND name = ?3",
                params![META_SITE, META_KIND, name],
                |row| row.get(0),
            )
            .context("Failed to count the runs of an rtk command")?;
        Ok(count)
    }

    pub fn attribution_entries(&self, days: u32) -> Result<Vec<AttributionEntry>> {
        let cutoff = (Utc::now() - chrono::Duration::days(days as i64))
            .format("%Y-%m-%d")
            .to_string();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT site, kind, name, SUM(calls), SUM(tokens_in), SUM(tokens_out)
             FROM engine_attribution
             WHERE day >= ?1
             GROUP BY site, kind, name
             ORDER BY site, kind, name",
            )
            .context("Failed to prepare the engine attribution query")?;
        let rows = stmt
            .query_map(params![cutoff], |row| {
                Ok(AttributionEntry {
                    site: row.get(0)?,
                    kind: row.get(1)?,
                    name: row.get(2)?,
                    calls: row.get(3)?,
                    tokens_in: row.get(4)?,
                    tokens_out: row.get(5)?,
                })
            })
            .context("Failed to query the engine attribution rows")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Failed to read an engine attribution row")?;
        Ok(rows)
    }

    pub fn attribution(&self, kind: &str, days: u32) -> Result<Vec<AttributionRow>> {
        self.attribution_query(None, kind, days)
    }

    pub fn attribution_site(
        &self,
        site: &str,
        kind: &str,
        days: u32,
    ) -> Result<Vec<AttributionRow>> {
        self.attribution_query(Some(site), kind, days)
    }

    fn attribution_query(
        &self,
        site: Option<&str>,
        kind: &str,
        days: u32,
    ) -> Result<Vec<AttributionRow>> {
        let cutoff = (Utc::now() - chrono::Duration::days(days as i64))
            .format("%Y-%m-%d")
            .to_string();
        let mut stmt = self.conn.prepare(
            "SELECT name, SUM(calls), SUM(tokens_in), SUM(tokens_out)
             FROM engine_attribution
             WHERE kind = ?1 AND day >= ?2 AND (?3 IS NULL OR site = ?3)
             GROUP BY site, name
             ORDER BY SUM(tokens_in) - SUM(tokens_out) DESC",
        )?;
        let rows = stmt
            .query_map(params![kind, cutoff, site], |row| {
                Ok(AttributionRow {
                    name: row.get(0)?,
                    calls: row.get(1)?,
                    tokens_in: row.get(2)?,
                    tokens_out: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn cleanup_old(&self) -> Result<()> {
        let Some(cutoff) = Utc::now().checked_sub_signed(chrono::Duration::days(self.history_days))
        else {
            return Ok(());
        };
        let cutoff_day = cutoff.format("%Y-%m-%d").to_string();
        let cutoff = cutoff.to_rfc3339();
        self.conn
            .execute("DELETE FROM commands WHERE timestamp < ?1", params![cutoff])?;
        self.conn.execute(
            "DELETE FROM recall_events WHERE timestamp < ?1",
            params![cutoff],
        )?;
        self.conn.execute(
            "DELETE FROM parse_failures WHERE timestamp < ?1",
            params![cutoff],
        )?;
        self.conn.execute(
            "DELETE FROM hook_decisions WHERE timestamp < ?1",
            params![cutoff],
        )?;
        self.conn.execute(
            "DELETE FROM engine_attribution WHERE day < ?1",
            params![cutoff_day],
        )?;
        Ok(())
    }

    /// Delete all tracked data (commands + parse_failures + hook_decisions), resetting all stats to zero.
    pub fn reset_all(&self) -> Result<()> {
        // A reset needs every table, so the migration gets another chance. A step that
        // still fails stops the reset only if it left a table out, and that error says
        // why.
        if self.conn.behind.is_some() {
            let _ = run_schema_migrations(&self.conn.conn, MigrationMode::Always);
        }
        self.conn
            .execute_batch(
                "BEGIN;
                 DELETE FROM commands;
                 DELETE FROM parse_failures;
                 DELETE FROM hook_decisions;
                 DELETE FROM recall_events;
                 DELETE FROM engine_attribution;
                 DELETE FROM classifier_cache;
                 COMMIT;",
            )
            .context("Failed to reset tracking database")?;
        Ok(())
    }

    /// Record each recall emission, including empty matches, partial writes and
    /// repeated reads. Legacy hash lookups have no source ownership.
    pub fn record_recall_event(
        &self,
        emitted_bytes: usize,
        source_invocation_id: Option<&str>,
        source_capture_id: Option<&str>,
    ) -> Result<()> {
        let Some(event_id) = super::invocation::new_id() else {
            return Ok(());
        };
        self.conn
            .execute(
                "INSERT INTO recall_events
             (event_id, timestamp, project_path, invoking_id, source_invocation_id,
              source_capture_id, emitted_bytes, output_tokens)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    event_id,
                    Utc::now().to_rfc3339(),
                    current_project_path_string(),
                    super::invocation::current(),
                    source_invocation_id,
                    source_capture_id,
                    emitted_bytes as i64,
                    estimate_tokens_from_len(emitted_bytes) as i64
                ],
            )
            .context("record recall output event")?;
        self.cleanup_old()
    }

    pub fn output_accounting(&self, project: Option<&str>) -> Result<OutputAccounting> {
        let (exact, prefix) = project_filter_params(project);
        let (input, output, unknown, oversized): (i64, i64, i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(input_tokens) FILTER (WHERE input_tokens BETWEEN 0 AND ?3), 0),
                    COALESCE(SUM(output_tokens) FILTER (WHERE input_tokens BETWEEN 0 AND ?3), 0),
                    COALESCE(SUM(invocation_id IS NULL) FILTER (WHERE input_tokens BETWEEN 0 AND ?3), 0),
                    COALESCE(SUM(input_tokens NOT BETWEEN 0 AND ?3), 0)
             FROM commands WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)",
            params![exact, prefix, HEADLINE_INPUT_CAP_TOKENS as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let (retrieved, events, unattributed): (i64, i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(output_tokens), 0), COUNT(*),
                    COALESCE(SUM(source_invocation_id IS NULL), 0) FROM recall_events
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)",
            params![exact, prefix],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(OutputAccounting {
            scope: "headline-eligible initial commands and all observed recall outputs are separate cohorts by event date and project",
            retention_days: self.history_days,
            measurement_complete: false,
            initial_input_tokens: input,
            initial_output_tokens: output,
            retrieved_output_tokens: retrieved,
            initial_oversized_excluded: oversized,
            recall_events: events,
            unattributed_recall_events: unattributed,
            commands_without_invocation_id: unknown,
        })
    }

    pub fn invocation_history(
        &self,
        limit: usize,
        project: Option<&str>,
    ) -> Result<Vec<InvocationRecord>> {
        let (exact, prefix) = project_filter_params(project);
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.timestamp, c.invocation_id, c.rtk_cmd, c.input_tokens, c.output_tokens, c.saved_tokens
             FROM commands c
             WHERE (?1 IS NULL OR c.project_path = ?1 OR c.project_path GLOB ?2)
             ORDER BY c.timestamp DESC, c.id DESC LIMIT ?3"
        )?;
        let rows = stmt.query_map(params![exact, prefix, limit.min(1000) as i64], |r| {
            Ok(InvocationRecord {
                id: r.get(0)?,
                timestamp: r.get(1)?,
                invocation_id: r.get(2)?,
                rtk_cmd: r.get(3)?,
                input_tokens: r.get(4)?,
                output_tokens: r.get(5)?,
                saved_tokens: r.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read invocation history")
    }

    pub fn recall_event_history(
        &self,
        limit: usize,
        project: Option<&str>,
    ) -> Result<Vec<RecallEventRecord>> {
        let (exact, prefix) = project_filter_params(project);
        let mut stmt = self.conn.prepare(
            "SELECT event_id, timestamp, invoking_id, source_invocation_id, source_capture_id,
                    emitted_bytes, output_tokens FROM recall_events
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
             ORDER BY timestamp DESC, rowid DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![exact, prefix, limit.min(1000) as i64], |r| {
            Ok(RecallEventRecord {
                event_id: r.get(0)?,
                timestamp: r.get(1)?,
                invoking_id: r.get(2)?,
                source_invocation_id: r.get(3)?,
                source_capture_id: r.get(4)?,
                emitted_bytes: r.get(5)?,
                output_tokens: r.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("read recall events")
    }

    /// Record a parse failure for analytics.
    ///
    /// Captures the current working directory in `project_path`, the same way
    /// [`record`](Self::record) does, so failures and successes can be compared
    /// within one project.
    pub fn record_parse_failure(
        &self,
        raw_command: &str,
        error_message: &str,
        fallback_succeeded: bool,
    ) -> Result<()> {
        self.record_parse_failure_in(
            &current_project_path_string(),
            raw_command,
            error_message,
            fallback_succeeded,
        )
    }

    /// [`record_parse_failure`](Self::record_parse_failure) for an explicit project.
    pub(crate) fn record_parse_failure_in(
        &self,
        project_path: &str,
        raw_command: &str,
        error_message: &str,
        fallback_succeeded: bool,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO parse_failures (timestamp, raw_command, error_message, fallback_succeeded, project_path)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                Utc::now().to_rfc3339(),
                raw_command,
                error_message,
                fallback_succeeded as i32,
                project_path,
            ],
        )
        .inspect_err(|e| warn_if_missing_table("record_parse_failure", e))?;
        self.cleanup_old()?;
        Ok(())
    }

    /// Record a PreToolUse hook decision at the moment the hook actually ran.
    ///
    /// Deliberately does *not* run the full `cleanup_old()` (which sweeps
    /// `commands`/`parse_failures` too) unconditionally — this fires on every
    /// single Bash tool call (the hook's hot path, under the project's <10ms
    /// latency budget), so a 3-table DELETE sweep here would tax every command,
    /// not just RTK-covered ones. Retention mostly piggybacks on whatever cadence
    /// `record()`/`record_parse_failure()` already run cleanup at, but a user whose
    /// commands are almost entirely `Deny`/`Defer`'d may rarely trigger either of
    /// those, so `hook_decisions` alone still gets a `maybe_cleanup_hook_decisions`
    /// sweep — sampled, not every call — as a backstop against unbounded growth.
    #[allow(clippy::too_many_arguments)]
    pub fn record_hook_decision(
        &self,
        session_id: &str,
        tool_use_id: &str,
        project_path: &str,
        raw_cmd: &str,
        decision: HookOutcome,
        rewritten_cmd: Option<&str>,
        rtk_version: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO hook_decisions (timestamp, session_id, tool_use_id, project_path, raw_cmd, decision, rewritten_cmd, rtk_version)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                Utc::now().to_rfc3339(),
                session_id,
                tool_use_id,
                project_path,
                raw_cmd,
                decision.as_str(),
                rewritten_cmd,
                rtk_version,
            ],
        )
        .inspect_err(|e| warn_if_missing_table("record_hook_decision", e))?;

        // The INSERT above already committed as its own autocommit statement —
        // whatever happens to the retention sweep must not be reported as if it
        // were *this* write failing (a caller like `log_hook_decision` prints
        // "hook_decisions logging failed" on `Err`, which would be a lie here:
        // the decision genuinely was recorded and is readable by `rtk discover`).
        // Best-effort only, same as the rest of this best-effort side channel.
        if let Err(e) = self.maybe_cleanup_hook_decisions(tool_use_id) {
            eprintln!("rtk: warning: hook_decisions retention sweep failed: {e}");
        }
        Ok(())
    }

    /// Sampled retention sweep for `hook_decisions` alone (not the full 3-table
    /// `cleanup_old()`), run on roughly 1-in-`HOOK_DECISIONS_CLEANUP_SAMPLE_RATE`
    /// calls to `record_hook_decision`. Bounds the table's growth for a user whose
    /// commands are mostly `Deny`/`Defer`'d — and so rarely trigger `record()`'s or
    /// `record_parse_failure()`'s own cleanup — without paying a DELETE on every
    /// single hook invocation.
    fn maybe_cleanup_hook_decisions(&self, tool_use_id: &str) -> Result<()> {
        const HOOK_DECISIONS_CLEANUP_SAMPLE_RATE: u32 = 500;
        if !should_sample_cleanup(tool_use_id, HOOK_DECISIONS_CLEANUP_SAMPLE_RATE) {
            return Ok(());
        }
        self.cleanup_hook_decisions()
    }

    /// The actual `hook_decisions` DELETE sweep, split out from
    /// `maybe_cleanup_hook_decisions` so it's directly callable (bypassing the
    /// sampling gate) from tests without needing to hit the 1-in-N chance for real.
    fn cleanup_hook_decisions(&self) -> Result<()> {
        let Some(cutoff) = Utc::now().checked_sub_signed(chrono::Duration::days(self.history_days))
        else {
            return Ok(());
        };
        self.conn.execute(
            "DELETE FROM hook_decisions WHERE timestamp < ?1",
            params![cutoff.to_rfc3339()],
        )?;
        Ok(())
    }

    /// Bulk-fetch every hook decision at or after `cutoff`, keyed by `tool_use_id`.
    ///
    /// Meant to be called once per `rtk discover` run (mirroring the existing
    /// single `Config::load()`/`hook_status()` snapshot pattern), so per-command
    /// lookups during the scan loop are in-memory instead of one query each.
    pub fn hook_decisions_since(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<HashMap<String, HookDecisionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT tool_use_id, decision
             FROM hook_decisions
             WHERE timestamp >= ?1",
        )?;
        let rows = stmt.query_map(params![cutoff.to_rfc3339()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;

        // Single pass: insert directly instead of collecting into an intermediate
        // Vec first and looping over that separately — this scales with
        // hook_decisions table size and runs once per `rtk discover` invocation.
        let mut out = HashMap::new();
        for row in rows {
            let (tool_use_id, decision) = row?;
            // Skip rows with an unrecognized decision string (e.g. written by a
            // future rtk version with a decision this build doesn't know) rather
            // than failing the whole query — `discover` just falls back to its
            // estimate heuristic for that command.
            if let Ok(decision) = decision.parse::<HookOutcome>() {
                out.insert(tool_use_id, HookDecisionRecord { decision });
            }
        }
        Ok(out)
    }

    pub fn hook_decision_counts(&self, since: DateTime<Utc>) -> Result<Vec<(&'static str, i64)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT decision, COUNT(*) FROM hook_decisions
             WHERE timestamp >= ?1
             GROUP BY decision
             ORDER BY decision",
            )
            .context("Failed to prepare the hook decision count query")?;
        let rows = stmt
            .query_map(params![since.to_rfc3339()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .context("Failed to query the hook decision counts")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Failed to read a hook decision count")?;
        Ok(rows
            .into_iter()
            .filter_map(|(decision, count)| {
                let outcome = decision.parse::<HookOutcome>().ok()?;
                Some((outcome.as_str(), count))
            })
            .collect())
    }

    pub fn deferred_hook_commands(
        &self,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT raw_cmd FROM hook_decisions
             WHERE decision = ?1 AND timestamp >= ?2
             ORDER BY timestamp DESC, id DESC
             LIMIT ?3",
            )
            .context("Failed to prepare the deferred command query")?;
        let rows = stmt
            .query_map(
                params![
                    HookOutcome::Defer.as_str(),
                    since.to_rfc3339(),
                    limit as i64
                ],
                |row| row.get::<_, String>(0),
            )
            .context("Failed to query the deferred commands")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Failed to read a deferred command")?;
        Ok(rows)
    }

    pub fn parse_failure_commands(&self, since: DateTime<Utc>) -> Result<Vec<(String, bool, i64)>> {
        let ts = since.format("%Y-%m-%dT%H:%M:%S").to_string();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT raw_command, fallback_succeeded, COUNT(*) FROM parse_failures
             WHERE timestamp >= ?1
             GROUP BY raw_command, fallback_succeeded
             ORDER BY raw_command, fallback_succeeded",
            )
            .context("Failed to prepare the parse failure query")?;
        let rows = stmt
            .query_map(params![ts], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .context("Failed to query the parse failures")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("Failed to read a parse failure row")?;
        Ok(rows)
    }

    /// Earliest timestamp among *currently-retained* hook decision rows, if any
    /// exist. NOT the date logging first began: `hook_decisions` is pruned by the
    /// same `tracking.history_days` window as the rest of the tracking DB (see
    /// `cleanup_hook_decisions`), so this rolls forward over time — on a
    /// long-running install it settles at roughly "now minus `tracking.history_days`",
    /// not the true install date.
    ///
    /// Used to tell `rtk discover` where the "measured" window currently starts —
    /// any scan range before this point falls back to the estimate-based heuristic,
    /// permanently (not just transitionally), since retention keeps pruning the
    /// tail as new rows come in.
    pub fn earliest_hook_decision_timestamp(&self) -> Result<Option<DateTime<Utc>>> {
        let ts: Option<String> =
            self.conn
                .query_row("SELECT MIN(timestamp) FROM hook_decisions", [], |row| {
                    row.get(0)
                })?;
        Ok(ts.and_then(|t| {
            DateTime::parse_from_rfc3339(&t)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        }))
    }

    /// Get parse failure summary filtered by project path.
    ///
    /// When `project_path` is `Some`, matches the exact working directory or any
    /// subdirectory — the same scoping rule the `commands` queries use.
    pub fn get_parse_failure_summary_filtered(
        &self,
        project_path: Option<&str>,
    ) -> Result<ParseFailureSummary> {
        let (project_exact, project_glob) = project_filter_params(project_path);
        let total: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM parse_failures
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)",
            params![project_exact, project_glob],
            |row| row.get(0),
        )?;

        let succeeded: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM parse_failures
             WHERE fallback_succeeded = 1
               AND (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)",
            params![project_exact, project_glob],
            |row| row.get(0),
        )?;

        let recovery_rate = if total > 0 {
            (succeeded as f64 / total as f64) * 100.0
        } else {
            0.0
        };

        // Top commands by frequency
        let mut stmt = self.conn.prepare(
            "SELECT raw_command, COUNT(*) as cnt
             FROM parse_failures
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
             GROUP BY raw_command
             ORDER BY cnt DESC
             LIMIT 10",
        )?;
        let top_commands = stmt
            .query_map(params![project_exact, project_glob], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        // Recent 10
        let mut stmt = self.conn.prepare(
            "SELECT timestamp, raw_command, error_message, fallback_succeeded, project_path
             FROM parse_failures
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
             ORDER BY timestamp DESC
             LIMIT 10",
        )?;
        let recent = stmt
            .query_map(params![project_exact, project_glob], |row| {
                Ok(ParseFailureRecord {
                    timestamp: row.get(0)?,
                    raw_command: row.get(1)?,
                    error_message: row.get(2)?,
                    fallback_succeeded: row.get::<_, i32>(3)? != 0,
                    // Pre-migration rows and standalone invocations carry ''
                    project_path: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ParseFailureSummary {
            total: total as usize,
            recovery_rate,
            top_commands,
            recent,
        })
    }

    /// Get overall summary statistics across all recorded commands.
    ///
    /// Returns aggregated metrics including:
    /// - Total commands, tokens (input/output/saved)
    /// - Average savings percentage and execution time
    /// - Top 10 commands by tokens saved
    /// - Last 30 days of activity
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::Tracker;
    ///
    /// let tracker = Tracker::new()?;
    /// let summary = tracker.get_summary()?;
    /// println!("Saved {} tokens ({:.1}%)",
    ///     summary.total_saved, summary.avg_savings_pct);
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    #[allow(dead_code)]
    pub fn get_summary(&self) -> Result<GainSummary> {
        self.get_summary_filtered(None) // delegate to filtered variant
    }

    /// Get summary statistics filtered by project path. // added
    ///
    /// When `project_path` is `Some`, matches the exact working directory
    /// or any subdirectory (prefix match with path separator).
    pub fn get_summary_filtered(&self, project_path: Option<&str>) -> Result<GainSummary> {
        self.get_summary_with_commands(project_path, &CommandQuery::default())
    }

    /// Get scoped summary totals with an independently selected command table.
    pub fn get_summary_with_commands(
        &self,
        project_path: Option<&str>,
        commands: &CommandQuery,
    ) -> Result<GainSummary> {
        let (project_exact, project_glob) = project_filter_params(project_path); // added
        let mut total_commands = 0usize;
        let mut total_input = 0usize;
        let mut total_output = 0usize;
        let mut total_saved = 0i64;
        let mut total_time_ms = 0u64;
        let mut oversized_excluded = 0usize;
        let mut timed_commands = 0usize;

        let mut stmt = self.conn.prepare(
            "SELECT rtk_cmd, input_tokens, output_tokens, saved_tokens, exec_time_ms
             FROM commands
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)", // added: project filter
        )?;

        let rows = stmt.query_map(params![project_exact, project_glob], |row| {
            // added: params
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? as usize,
                row.get::<_, i64>(2)? as usize,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)? as u64,
            ))
        })?;

        for row in rows {
            let (rtk_cmd, input, output, saved, time_ms) = row?;
            if input > HEADLINE_INPUT_CAP_TOKENS {
                oversized_excluded += 1;
                continue;
            }
            total_commands += 1;
            total_input += input;
            total_output += output;
            total_saved += saved;
            if is_timed_command(&rtk_cmd) {
                total_time_ms += time_ms;
                timed_commands += 1;
            }
        }

        let avg_savings_pct = if total_input > 0 {
            (total_saved as f64 / total_input as f64) * 100.0
        } else {
            0.0
        };

        let avg_time_ms = average_time_ms(total_time_ms, timed_commands);

        let by_command = self.get_by_command(project_path, commands)?;
        let by_day = self.get_by_day(project_path)?; // added: pass project filter

        Ok(GainSummary {
            total_commands,
            total_input,
            total_output,
            total_saved,
            avg_savings_pct,
            total_time_ms,
            avg_time_ms,
            by_command,
            by_day,
            oversized_excluded,
        })
    }

    /// Filter, rank, and limit command groups without changing their recorded metrics.
    pub fn get_by_command(
        &self,
        project_path: Option<&str>,
        query: &CommandQuery,
    ) -> Result<Vec<CommandStats>> {
        let (project_exact, project_glob) = project_filter_params(project_path);
        let timing = timing_sql("rtk_cmd");
        let order_by = match query.sort {
            CommandSort::Saved => "SUM(saved_tokens)",
            CommandSort::Count => "COUNT(*)",
            CommandSort::Ratio => "weighted_rate",
        };
        let direction = if query.reverse { "ASC" } else { "DESC" };
        let limit = if query.limit == 0 {
            -1
        } else {
            i64::try_from(query.limit).unwrap_or(i64::MAX)
        };
        // Only closed enum values select SQL syntax; all user text remains bound data.
        let sql = format!(
            "SELECT rtk_cmd, COUNT(*), SUM(saved_tokens),
                    CASE WHEN SUM(input_tokens) > 0 THEN SUM(saved_tokens) * 100.0 / SUM(input_tokens) ELSE 0.0 END AS weighted_rate,
                    COALESCE(AVG(CASE WHEN {timing} = 1 THEN exec_time_ms END), 0.0)
             FROM commands
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
               AND (?3 IS NULL OR instr(rtk_cmd, ?3) > 0)
               AND (?4 IS NULL OR instr(rtk_cmd, ?4) = 0)
             GROUP BY rtk_cmd
             ORDER BY {order_by} {direction}, rtk_cmd ASC
             LIMIT ?5"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                project_exact,
                project_glob,
                query.filter,
                query.exclude,
                limit
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as usize,
                    row.get::<_, i64>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, f64>(4)? as u64,
                ))
            },
        )?;

        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// The ten largest net-regressing command groups, independent of the top savers.
    pub fn get_regressions_filtered(
        &self,
        project_path: Option<&str>,
    ) -> Result<Vec<CommandStats>> {
        let (project_exact, project_glob) = project_filter_params(project_path);
        let mut stmt = self.conn.prepare(
            "SELECT rtk_cmd, COUNT(*), SUM(saved_tokens),
                    CASE WHEN SUM(input_tokens) > 0 THEN SUM(saved_tokens) * 100.0 / SUM(input_tokens) ELSE 0.0 END,
                    AVG(exec_time_ms)
             FROM commands
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
             GROUP BY rtk_cmd
             HAVING SUM(saved_tokens) < 0
             ORDER BY SUM(saved_tokens) ASC, rtk_cmd ASC
             LIMIT 10",
        )?;
        let rows = stmt.query_map(params![project_exact, project_glob], |row| {
            Ok((
                row.get(0)?,
                row.get::<_, i64>(1)? as usize,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, f64>(4)? as u64,
            ))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn get_by_day(
        &self,
        project_path: Option<&str>, // added
    ) -> Result<Vec<(String, i64)>> {
        let (project_exact, project_glob) = project_filter_params(project_path); // added
        let mut stmt = self.conn.prepare(
            "SELECT DATE(timestamp), SUM(saved_tokens)
             FROM commands
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
             GROUP BY DATE(timestamp)
             ORDER BY DATE(timestamp) DESC
             LIMIT 30", // added: project filter in WHERE
        )?;

        let rows = stmt.query_map(params![project_exact, project_glob], |row| {
            // added: params
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;

        let mut result: Vec<_> = rows.collect::<Result<Vec<_>, _>>()?;
        result.reverse();
        Ok(result)
    }

    /// Get daily statistics for all recorded days.
    ///
    /// Returns one [`DayStats`] per day with commands executed, tokens saved,
    /// and execution time metrics. Results are ordered chronologically (oldest first).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::Tracker;
    ///
    /// let tracker = Tracker::new()?;
    /// let days = tracker.get_all_days()?;
    /// for day in days.iter().take(7) {
    ///     println!("{}: {} commands, {} tokens saved",
    ///         day.date, day.commands, day.saved_tokens);
    /// }
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn get_all_days(&self) -> Result<Vec<DayStats>> {
        self.get_all_days_filtered(None) // delegate to filtered variant
    }

    /// Get daily statistics filtered by project path. // added
    pub fn get_all_days_filtered(&self, project_path: Option<&str>) -> Result<Vec<DayStats>> {
        let (project_exact, project_glob) = project_filter_params(project_path); // added
        let timing = timing_sql("rtk_cmd");
        let mut stmt = self.conn.prepare(
            &format!(
                "SELECT
                DATE(timestamp) as date,
                COUNT(*) as commands,
                SUM(input_tokens) as input,
                SUM(output_tokens) as output,
                SUM(saved_tokens) as saved,
                SUM(CASE WHEN {timing} = 1 THEN exec_time_ms ELSE 0 END) as total_time,
                SUM(CASE WHEN {timing} = 1 THEN 1 ELSE 0 END) as timed_commands
             FROM commands
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
               AND input_tokens <= ?3
             GROUP BY DATE(timestamp)
             ORDER BY DATE(timestamp) DESC"
            ), // added: project filter
        )?;

        let rows = stmt.query_map(
            params![
                project_exact,
                project_glob,
                HEADLINE_INPUT_CAP_TOKENS as i64
            ],
            |row| {
                // added: params
                let input = row.get::<_, i64>(2)? as usize;
                let saved = row.get::<_, i64>(4)?;
                let commands = row.get::<_, i64>(1)? as usize;
                let total_time = row.get::<_, i64>(5)? as u64;
                let timed_commands = row.get::<_, i64>(6)? as usize;
                let savings_pct = if input > 0 {
                    (saved as f64 / input as f64) * 100.0
                } else {
                    0.0
                };

                Ok(DayStats {
                    date: row.get(0)?,
                    commands,
                    input_tokens: input,
                    output_tokens: row.get::<_, i64>(3)? as usize,
                    saved_tokens: saved,
                    savings_pct,
                    total_time_ms: total_time,
                    avg_time_ms: average_time_ms(total_time, timed_commands),
                    timed_commands,
                })
            },
        )?;

        let mut result: Vec<_> = rows.collect::<Result<Vec<_>, _>>()?;
        result.reverse();
        Ok(result)
    }

    /// Get weekly statistics grouped by week.
    ///
    /// Returns one [`WeekStats`] per week with aggregated metrics.
    /// Weeks run from Monday through Sunday. Results ordered chronologically.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::Tracker;
    ///
    /// let tracker = Tracker::new()?;
    /// let weeks = tracker.get_by_week()?;
    /// for week in weeks {
    ///     println!("{} to {}: {} tokens saved",
    ///         week.week_start, week.week_end, week.saved_tokens);
    /// }
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn get_by_week(&self) -> Result<Vec<WeekStats>> {
        self.get_by_week_filtered(None) // delegate to filtered variant
    }

    /// Get weekly statistics filtered by project path. // added
    pub fn get_by_week_filtered(&self, project_path: Option<&str>) -> Result<Vec<WeekStats>> {
        let (project_exact, project_glob) = project_filter_params(project_path); // added
        let timing = timing_sql("rtk_cmd");
        let mut stmt = self.conn.prepare(
            &format!(
                "SELECT
                DATE(timestamp, 'weekday 0', '-6 days') as week_start,
                DATE(timestamp, 'weekday 0') as week_end,
                COUNT(*) as commands,
                SUM(input_tokens) as input,
                SUM(output_tokens) as output,
                SUM(saved_tokens) as saved,
                SUM(CASE WHEN {timing} = 1 THEN exec_time_ms ELSE 0 END) as total_time,
                SUM(CASE WHEN {timing} = 1 THEN 1 ELSE 0 END) as timed_commands
             FROM commands
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
               AND input_tokens <= ?3
             GROUP BY week_start
             ORDER BY week_start DESC"
            ), // added: project filter
        )?;

        let rows = stmt.query_map(
            params![
                project_exact,
                project_glob,
                HEADLINE_INPUT_CAP_TOKENS as i64
            ],
            |row| {
                // added: params
                let input = row.get::<_, i64>(3)? as usize;
                let saved = row.get::<_, i64>(5)?;
                let commands = row.get::<_, i64>(2)? as usize;
                let total_time = row.get::<_, i64>(6)? as u64;
                let timed_commands = row.get::<_, i64>(7)? as usize;
                let savings_pct = if input > 0 {
                    (saved as f64 / input as f64) * 100.0
                } else {
                    0.0
                };

                Ok(WeekStats {
                    week_start: row.get(0)?,
                    week_end: row.get(1)?,
                    commands,
                    input_tokens: input,
                    output_tokens: row.get::<_, i64>(4)? as usize,
                    saved_tokens: saved,
                    savings_pct,
                    total_time_ms: total_time,
                    avg_time_ms: average_time_ms(total_time, timed_commands),
                    timed_commands,
                })
            },
        )?;

        let mut result: Vec<_> = rows.collect::<Result<Vec<_>, _>>()?;
        result.reverse();
        Ok(result)
    }

    /// Get monthly statistics grouped by month.
    ///
    /// Returns one [`MonthStats`] per month (YYYY-MM format) with aggregated metrics.
    /// Results ordered chronologically.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::Tracker;
    ///
    /// let tracker = Tracker::new()?;
    /// let months = tracker.get_by_month()?;
    /// for month in months {
    ///     println!("{}: {} tokens saved ({:.1}%)",
    ///         month.month, month.saved_tokens, month.savings_pct);
    /// }
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn get_by_month(&self) -> Result<Vec<MonthStats>> {
        self.get_by_month_filtered(None) // delegate to filtered variant
    }

    /// Get monthly statistics filtered by project path. // added
    pub fn get_by_month_filtered(&self, project_path: Option<&str>) -> Result<Vec<MonthStats>> {
        let (project_exact, project_glob) = project_filter_params(project_path); // added
        let timing = timing_sql("rtk_cmd");
        let mut stmt = self.conn.prepare(
            &format!(
                "SELECT
                strftime('%Y-%m', timestamp) as month,
                COUNT(*) as commands,
                SUM(input_tokens) as input,
                SUM(output_tokens) as output,
                SUM(saved_tokens) as saved,
                SUM(CASE WHEN {timing} = 1 THEN exec_time_ms ELSE 0 END) as total_time,
                SUM(CASE WHEN {timing} = 1 THEN 1 ELSE 0 END) as timed_commands
             FROM commands
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
               AND input_tokens <= ?3
             GROUP BY month
             ORDER BY month DESC"
            ), // added: project filter
        )?;

        let rows = stmt.query_map(
            params![
                project_exact,
                project_glob,
                HEADLINE_INPUT_CAP_TOKENS as i64
            ],
            |row| {
                // added: params
                let input = row.get::<_, i64>(2)? as usize;
                let saved = row.get::<_, i64>(4)?;
                let commands = row.get::<_, i64>(1)? as usize;
                let total_time = row.get::<_, i64>(5)? as u64;
                let timed_commands = row.get::<_, i64>(6)? as usize;
                let savings_pct = if input > 0 {
                    (saved as f64 / input as f64) * 100.0
                } else {
                    0.0
                };

                Ok(MonthStats {
                    month: row.get(0)?,
                    commands,
                    input_tokens: input,
                    output_tokens: row.get::<_, i64>(3)? as usize,
                    saved_tokens: saved,
                    savings_pct,
                    total_time_ms: total_time,
                    avg_time_ms: average_time_ms(total_time, timed_commands),
                    timed_commands,
                })
            },
        )?;

        let mut result: Vec<_> = rows.collect::<Result<Vec<_>, _>>()?;
        result.reverse();
        Ok(result)
    }

    /// Get recent command history.
    ///
    /// Returns up to `limit` most recent command records, ordered by timestamp (newest first).
    ///
    /// # Arguments
    ///
    /// - `limit`: Maximum number of records to return
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::Tracker;
    ///
    /// let tracker = Tracker::new()?;
    /// let recent = tracker.get_recent(10)?;
    /// for cmd in recent {
    ///     println!("{}: {} saved {:.1}%",
    ///         cmd.timestamp, cmd.rtk_cmd, cmd.savings_pct);
    /// }
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    #[allow(dead_code)]
    pub fn get_recent(&self, limit: usize) -> Result<Vec<CommandRecord>> {
        self.get_recent_filtered(limit, None) // delegate to filtered variant
    }

    /// Get recent command history filtered by project path. // added
    pub fn get_recent_filtered(
        &self,
        limit: usize,
        project_path: Option<&str>,
    ) -> Result<Vec<CommandRecord>> {
        let (project_exact, project_glob) = project_filter_params(project_path); // added
        let mut stmt = self.conn.prepare(
            "SELECT timestamp, rtk_cmd, saved_tokens, savings_pct
             FROM commands
             WHERE (?1 IS NULL OR project_path = ?1 OR project_path GLOB ?2)
             ORDER BY timestamp DESC
             LIMIT ?3", // added: project filter
        )?;

        let rows = stmt.query_map(
            params![project_exact, project_glob, limit as i64], // added: project params
            |row| {
                Ok(CommandRecord {
                    timestamp: DateTime::parse_from_rfc3339(&row.get::<_, String>(0)?)
                        .map(|dt| dt.with_timezone(&Utc))
                        .unwrap_or_else(|_| Utc::now()),
                    rtk_cmd: row.get(1)?,
                    saved_tokens: row.get::<_, i64>(2)?,
                    savings_pct: row.get(3)?,
                })
            },
        )?;

        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Count commands since a given timestamp (for telemetry).
    pub fn count_commands_since(&self, since: chrono::DateTime<chrono::Utc>) -> Result<i64> {
        let ts = since.format("%Y-%m-%dT%H:%M:%S").to_string();
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM commands WHERE timestamp >= ?1",
            params![ts],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Get top N commands by frequency (for telemetry): the tool of each row, as
    /// `command_label` reads it, so `rtk curl <url>` rows rank together however their
    /// arguments differ.
    pub fn top_commands(&self, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(&format!(
            "WITH split AS (
                 SELECT {} AS rest FROM commands
             )
             SELECT {} AS tool, COUNT(*) AS cnt FROM split GROUP BY tool",
            tracked_program_rest_sql(),
            first_word_key_sql("rest")
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut counts: HashMap<String, i64> = HashMap::new();
        for (key, count) in rows.filter_map(|r| r.ok()) {
            let word = key_word(key);
            let tool = tool_name(&word);
            if !tool.is_empty() {
                *counts.entry(tool.to_string()).or_default() += count;
            }
        }
        let mut top: Vec<(String, i64)> = counts.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(limit);
        Ok(top.into_iter().map(|(tool, _)| tool).collect())
    }

    /// Get overall savings percentage (for telemetry).
    pub fn overall_savings_pct(&self) -> Result<f64> {
        let (total_input, total_saved): (i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(input_tokens), 0), COALESCE(SUM(saved_tokens), 0) FROM commands",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if total_input > 0 {
            Ok((total_saved as f64 / total_input as f64) * 100.0)
        } else {
            Ok(0.0)
        }
    }

    /// Get total tokens saved across all tracked commands (for telemetry).
    pub fn total_tokens_saved(&self) -> Result<i64> {
        let saved: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(saved_tokens), 0) FROM commands",
            [],
            |row| row.get(0),
        )?;
        Ok(saved)
    }

    /// Get tokens saved in the last 24 hours (for telemetry).
    pub fn tokens_saved_24h(&self, since: chrono::DateTime<chrono::Utc>) -> Result<i64> {
        let ts = since.format("%Y-%m-%dT%H:%M:%S").to_string();
        let saved: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(saved_tokens), 0) FROM commands WHERE timestamp >= ?1",
            params![ts],
            |row| row.get(0),
        )?;
        Ok(saved)
    }

    /// Top N passthrough commands (0% savings) — commands missing a filter.
    /// Groups by the program's file name only, to avoid leaking arguments or a
    /// path into telemetry.
    pub fn top_passthrough(&self, limit: usize) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {} AS program, COUNT(*) AS cnt FROM commands
             WHERE input_tokens = 0 AND output_tokens = 0
             GROUP BY program",
            first_word_key_sql("original_cmd")
        ))?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut counts: HashMap<String, i64> = HashMap::new();
        for (key, count) in rows.filter_map(|r| r.ok()) {
            let word = key_word(key);
            let program = tool_name(&word);
            if !program.is_empty() {
                *counts.entry(program.to_string()).or_default() += count;
            }
        }
        let mut top: Vec<(String, i64)> = counts.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        top.truncate(limit);
        Ok(top)
    }

    /// Count parse failures in the last 24 hours.
    pub fn parse_failures_since(&self, since: chrono::DateTime<chrono::Utc>) -> Result<i64> {
        let ts = since.format("%Y-%m-%dT%H:%M:%S").to_string();
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM parse_failures WHERE timestamp >= ?1",
            params![ts],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Count commands with low savings (<30%) — filters that need improvement.
    ///
    /// Uses the same weighted rate as `get_by_command`, `SUM(saved_tokens) / SUM(input_tokens)`
    /// over every call of the command, so that a handful of 0%-savings passthrough calls don't
    /// dilute a filter that genuinely performs well on high-volume invocations, and so that the
    /// figure sent here is the one `rtk gain` prints for the same command. A net-regressing
    /// command (negative rate) is listed: it is the filter most in need of improvement. Exact
    /// 0% is left out, `passthrough_top` already reports it, and a command whose calls never
    /// had any input carries no signal, so it is skipped rather than reported as 0%.
    pub fn low_savings_commands(&self, limit: usize) -> Result<Vec<(String, f64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT rtk_cmd,
                    SUM(saved_tokens) * 100.0 / SUM(input_tokens) AS sav
             FROM commands
             GROUP BY rtk_cmd
             HAVING SUM(input_tokens) > 0 AND sav < 30.0 AND sav <> 0.0
             ORDER BY COUNT(*) DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            let cmd: String = row.get(0)?;
            let sav: f64 = row.get(1)?;
            let short = command_label(&cmd);
            Ok((short, sav))
        })?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Average savings percentage per command (unweighted across command names — each distinct
    /// command counts once, regardless of how many times it was invoked).
    ///
    /// The *inner* rate per command is weighted by volume (`SUM(saved)/SUM(input)`) so that
    /// passthrough calls don't dilute a command's own rate. The *outer* average across command
    /// names stays unweighted — this is intentional: it gives equal weight to every filter
    /// instead of being dominated by the most-called one. Documented in `docs/TELEMETRY.md`.
    /// A command whose calls never had any input carries no signal about its filter and is
    /// skipped, not counted as 0%.
    ///
    /// Keeps the honest signed value: a command whose filter consistently emits
    /// more than it saves yields a negative average, mirroring `overall_savings_pct`
    /// and the signed per-command `savings_pct` (see `record`). Only the upper end is
    /// bounded (a real saving never exceeds 100%); telemetry consumers assert on that,
    /// not on a `0..=100` floor.
    pub fn avg_savings_per_command(&self) -> Result<f64> {
        let avg: f64 = self.conn.query_row(
            "SELECT COALESCE(AVG(cmd_rate), 0.0) FROM (
                SELECT rtk_cmd,
                       SUM(saved_tokens) * 100.0 / SUM(input_tokens) AS cmd_rate
                FROM commands
                GROUP BY rtk_cmd
                HAVING SUM(input_tokens) > 0
            )",
            [],
            |row| row.get(0),
        )?;
        Ok(avg)
    }

    /// Count invocations of a specific meta-command (by rtk_cmd suffix).
    pub fn count_meta_command(&self, name: &str) -> Result<i64> {
        let pattern = format!("rtk {}", name);
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM commands WHERE rtk_cmd LIKE ?1 || '%'",
            params![pattern],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Days since first recorded command (installation age).
    pub fn first_seen_days(&self) -> Result<i64> {
        let oldest: Option<String> = self
            .conn
            .query_row("SELECT MIN(timestamp) FROM commands", [], |row| row.get(0))
            .map_err(|e| anyhow::anyhow!("Failed to query first seen timestamp: {e}"))?;
        match oldest {
            Some(ts) => {
                let now = Utc::now();
                let first = parse_stored_timestamp(&ts).unwrap_or(now);
                Ok((now - first).num_days().max(0))
            }
            None => Ok(0),
        }
    }

    /// Number of distinct active days in the last 30 days.
    pub fn active_days_30d(&self) -> Result<i64> {
        let since = (chrono::Utc::now() - chrono::Duration::days(30))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT DATE(timestamp)) FROM commands WHERE timestamp >= ?1",
            params![since],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Total number of recorded commands.
    pub fn commands_total(&self) -> Result<i64> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))?;
        Ok(count)
    }

    /// Ecosystem distribution as percentages (top categories by command prefix).
    pub fn ecosystem_mix(&self) -> Result<Vec<(String, f64)>> {
        let total: f64 = self.conn.query_row(
            "SELECT COUNT(*) FROM commands WHERE input_tokens > 0 AND timestamp >= datetime('now', '-90 days')",
            [],
            |row| row.get(0),
        )?;
        if total == 0.0 {
            return Ok(vec![]);
        }
        let mut stmt = self.conn.prepare(
            "SELECT rtk_cmd, COUNT(*) as cnt FROM commands
             WHERE input_tokens > 0 AND timestamp >= datetime('now', '-90 days')
             GROUP BY rtk_cmd ORDER BY cnt DESC",
        )?;
        let mut categories: std::collections::HashMap<String, f64> =
            std::collections::HashMap::new();
        let rows = stmt.query_map([], |row| {
            let cmd: String = row.get(0)?;
            let cnt: f64 = row.get(1)?;
            Ok((cmd, cnt))
        })?;
        for row in rows.flatten() {
            let cat = categorize_command(&row.0);
            *categories.entry(cat).or_default() += row.1;
        }
        let mut result: Vec<(String, f64)> = categories
            .into_iter()
            .map(|(cat, cnt)| (cat, (cnt / total * 100.0).round()))
            .collect();
        result.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        result.truncate(8);
        Ok(result)
    }

    /// Tokens saved in the last 30 days.
    pub fn tokens_saved_30d(&self) -> Result<i64> {
        let since = (chrono::Utc::now() - chrono::Duration::days(30))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        let saved: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(saved_tokens), 0) FROM commands WHERE timestamp >= ?1",
            params![since],
            |row| row.get(0),
        )?;
        Ok(saved)
    }

    pub fn tool_usage_since(&self, since: DateTime<Utc>) -> Result<Vec<ToolUsage>> {
        let ts = since.format("%Y-%m-%dT%H:%M:%S").to_string();
        let mut stmt = self
            .conn
            .prepare(&format!(
                "WITH split AS (
                 SELECT {} AS rest,
                        input_tokens, output_tokens, COALESCE(exec_time_ms, 0) AS exec_ms
                 FROM commands WHERE timestamp >= ?1
             )
             SELECT {} AS tool, COUNT(*), SUM(input_tokens), SUM(output_tokens), SUM(exec_ms)
             FROM split GROUP BY tool",
                tracked_program_rest_sql(),
                first_word_key_sql("rest")
            ))
            .context("Failed to prepare the per-tool usage query")?;
        let rows = stmt
            .query_map(params![ts], |row| {
                Ok(ToolUsage {
                    tool: row.get(0)?,
                    calls: row.get(1)?,
                    tokens_in: row.get(2)?,
                    tokens_out: row.get(3)?,
                    exec_ms: row.get(4)?,
                })
            })
            .context("Failed to query the per-tool usage")?;
        let mut usage: HashMap<String, ToolUsage> = HashMap::new();
        for row in rows.filter_map(|r| r.ok()) {
            let word = key_word(row.tool);
            let tool = tool_name(&word);
            if tool.is_empty() {
                continue;
            }
            let entry = usage.entry(tool.to_string()).or_default();
            entry.calls += row.calls;
            entry.tokens_in += row.tokens_in;
            entry.tokens_out += row.tokens_out;
            entry.exec_ms += row.exec_ms;
        }
        let mut tools: Vec<ToolUsage> = usage
            .into_iter()
            .map(|(tool, usage)| ToolUsage { tool, ..usage })
            .collect();
        tools.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.tool.cmp(&b.tool)));
        Ok(tools)
    }

    /// Number of distinct project paths.
    pub fn projects_count(&self) -> Result<i64> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT project_path) FROM commands WHERE project_path != ''",
            [],
            |row| row.get(0),
        )?;
        Ok(count)
    }
}

/// Map an rtk_cmd to an ecosystem category for telemetry.
fn categorize_command(rtk_cmd: &str) -> String {
    let words = stored_words(rtk_cmd);
    let tool = words.get(1).map_or("other", |word| tool_name(word));
    match tool {
        "git" | "gh" | "gt" => "git",
        "cargo" => "cargo",
        "npm" | "npx" | "pnpm" | "bun" | "bunx" | "deno" | "vitest" | "tsc" | "lint"
        | "prettier" | "next" | "playwright" | "prisma" => "js",
        "pytest" | "ruff" | "mypy" | "pip" | "sqlfluff" | "uv" => "python",
        "go" | "golangci-lint" => "go",
        "docker" | "kubectl" => "cloud",
        "rspec" | "rubocop" | "rake" => "ruby",
        "dotnet" => "dotnet",
        "ctest" => "cpp",
        "ls" | "tree" | "grep" | "find" | "wc" | "read" | "env" | "json" | "log" | "smart"
        | "diff" | "deps" | "summary" | "format" => "system",
        _ => "other",
    }
    .to_string()
}

/// Retention window for `cleanup_old`, from `tracking.history_days`.
///
/// A config that fails to load, including a `[tracking]` section that omits
/// `history_days` (the field has no serde default, so a partial section fails the
/// whole parse), reaches here as `cached_config`'s default, 90 days. A non-positive
/// value falls back to the default rather than being honored: a typo'd `0` would
/// otherwise delete the entire history on the next write.
fn configured_history_days() -> i64 {
    resolve_history_days(Some(
        crate::core::config::cached_config().tracking.history_days,
    ))
}

/// Clamping half of [`configured_history_days`], split out so it is testable without
/// touching the real config file.
fn resolve_history_days(configured: Option<u32>) -> i64 {
    configured
        .map(i64::from)
        .filter(|d| *d > 0)
        .unwrap_or(DEFAULT_HISTORY_DAYS)
}

/// The database to open: `RTK_DB_PATH` where set, otherwise the configured or
/// default path. In a test build it is the file the test named in
/// `RTK_DB_PATH` or its own configuration, or else its scratch database: an
/// exported `RTK_DB_PATH` names the developer's real one and is never read,
/// and neither is their `config.toml`.
///
/// A test exercising a command path reaches `TimedExecution::track`, which
/// builds its own `Tracker` and takes no path, leaving it no way to redirect
/// itself. The rows it writes are indistinguishable from real usage in the
/// developer's history.
pub(crate) fn get_db_path() -> Result<PathBuf> {
    // Priority 1: Environment variable RTK_DB_PATH
    if let Some(custom_path) = user_env::var("RTK_DB_PATH") {
        return Ok(PathBuf::from(custom_path));
    }

    // Priority 2: Configuration file, through `config::cached_config` rather
    // than a fresh `Config::load()`. This runs inside `Tracker::new()`, which
    // `log_hook_decision` calls on every PreToolUse hook invocation after
    // `hook_rewrite_params()` has already read the config, so without the
    // cache each Bash tool call would read and parse it twice. (A test build
    // loads afresh every time; see `cached_config`.)
    if let Some(db_path) = crate::core::config::cached_config()
        .tracking
        .database_path
        .clone()
    {
        return Ok(db_path);
    }

    // Priority 3: Default platform-specific location
    Ok(user_dirs::data_under(".").join(HISTORY_DB))
}

/// Open (creating if needed) the tracking DB, apply pragmas, and run schema
/// migrations per `mode`. Shared by `Tracker::new()` (hot path, gated) and
/// `ensure_schema_fresh` (`rtk init`, unconditional).
fn open_and_prepare(mode: MigrationMode) -> Result<Db> {
    let db::Opened { conn, behind } = db::open_and_migrate(&get_db_path()?, &SCHEMA, mode)?;
    Ok(Db { conn, behind })
}

/// Unconditionally re-run schema migrations, bypassing the `user_version` gate
/// `Tracker::new()` uses on its hot path. Meant to be called from `rtk init`
/// (not a hot path): this both pre-warms the schema during install/upgrade and
/// self-heals a table dropped/corrupted out-of-band after `user_version` was
/// already stamped current (see `warn_if_missing_table`) — `CREATE TABLE IF NOT
/// EXISTS`/`ALTER TABLE` are additive, so existing history is left untouched. A
/// database stamped by a newer build is stamped back to `SCHEMA_VERSION`, so
/// that build replays its own steps on its next open.
pub fn ensure_schema_fresh() -> Result<()> {
    open_and_prepare(MigrationMode::Always).map(|_| ())
}

/// Individual parse failure record.
#[derive(Debug)]
pub struct ParseFailureRecord {
    pub timestamp: String,
    pub raw_command: String,
    #[allow(dead_code)]
    pub error_message: String,
    pub fallback_succeeded: bool,
    /// Working directory the failure happened in ('' if unknown / pre-migration)
    pub project_path: String,
}

/// Aggregated parse failure summary.
#[derive(Debug)]
pub struct ParseFailureSummary {
    pub total: usize,
    pub recovery_rate: f64,
    pub top_commands: Vec<(String, usize)>,
    pub recent: Vec<ParseFailureRecord>,
}

pub fn record_meta_use_silent(name: &str) {
    if !get_db_path().is_ok_and(|path| path.exists()) {
        return;
    }
    if let Ok(tracker) = Tracker::new() {
        let _ = tracker.record_meta_use(name);
    }
}

pub struct MetaUse(pub Option<&'static str>);

impl Drop for MetaUse {
    fn drop(&mut self) {
        if let Some(name) = self.0 {
            record_meta_use_silent(name);
        }
    }
}

/// Record a parse failure without ever crashing.
/// Silently ignores all errors — used in the fallback path.
pub fn record_parse_failure_silent(raw_command: &str, error_message: &str, succeeded: bool) {
    if let Ok(tracker) = Tracker::new() {
        let _ = tracker.record_parse_failure(raw_command, error_message, succeeded);
    }
}

pub use rtk_text::{estimate_tokens, estimate_tokens_from_len};

/// Helper struct for timing command execution
/// Helper for timing command execution and tracking results.
///
/// Preferred API for tracking commands. Automatically measures execution time
/// and records token savings.
///
/// # Examples
///
/// ```ignore
/// use rtk::tracking::TimedExecution;
///
/// let timer = TimedExecution::start();
/// let input = execute_standard_command()?;
/// let output = execute_rtk_command()?;
/// timer.track("ls -la", "rtk ls", &input, &output);
/// # Ok::<(), anyhow::Error>(())
/// ```
pub struct TimedExecution {
    start: Instant,
}

impl TimedExecution {
    /// Start timing a command execution.
    ///
    /// Creates a new timer that starts measuring elapsed time immediately.
    /// Call [`track`](Self::track) or [`track_passthrough`](Self::track_passthrough)
    /// when the command completes.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::TimedExecution;
    ///
    /// let timer = TimedExecution::start();
    /// // ... execute command ...
    /// timer.track("cmd", "rtk cmd", "input", "output");
    /// ```
    pub fn start() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    /// Track the command with elapsed time and token counts.
    ///
    /// Records the command execution with:
    /// - Elapsed time since [`start`](Self::start)
    /// - Token counts estimated from input/output strings
    /// - Calculated savings metrics
    ///
    /// # Arguments
    ///
    /// - `original_cmd`: Standard command (e.g., "ls -la")
    /// - `rtk_cmd`: RTK command used (e.g., "rtk ls")
    /// - `input`: Standard command output (for token estimation)
    /// - `output`: RTK command output (for token estimation)
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::TimedExecution;
    ///
    /// let timer = TimedExecution::start();
    /// let input = "long output...";
    /// let output = "short output";
    /// timer.track("ls -la", "rtk ls", input, output);
    /// ```
    pub fn track(&self, original_cmd: &str, rtk_cmd: &str, input: &str, output: &str) {
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        let input_tokens = estimate_tokens(input);
        let output_tokens = estimate_tokens(output);

        if let Ok(tracker) = Tracker::new() {
            let _ = tracker.record(
                original_cmd,
                rtk_cmd,
                input_tokens,
                output_tokens,
                elapsed_ms,
            );
        }
    }

    /// Like [`track`](Self::track), but the input size is supplied as a raw byte
    /// count instead of a `&str`. For callers whose captured input is non-UTF-8
    /// bytes (e.g. a Latin-1 blob): measuring the decoded string would count the
    /// transcoded (inflated) length rather than what the wrapped command emitted,
    /// overstating the reduction.
    pub fn track_bytes(&self, original_cmd: &str, rtk_cmd: &str, input_len: usize, output: &str) {
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        let input_tokens = estimate_tokens_from_len(input_len);
        let output_tokens = estimate_tokens(output);

        if let Ok(tracker) = Tracker::new() {
            let _ = tracker.record(
                original_cmd,
                rtk_cmd,
                input_tokens,
                output_tokens,
                elapsed_ms,
            );
        }
    }

    /// Track passthrough commands (timing-only, no token counting).
    ///
    /// For commands that stream output or run interactively where output
    /// cannot be captured. Records execution time but sets tokens to 0
    /// (does not dilute savings statistics). Its canonical stored label keeps
    /// the row out of the `rtk gain` exec-time aggregates, since its duration
    /// is the wrapped process's lifetime, not filtering work.
    ///
    /// # Arguments
    ///
    /// - `original_cmd`: Standard command (e.g., "git tag --list")
    /// - `rtk_cmd`: the row's RTK column, built with `passthrough_label` (e.g.,
    ///   "rtk:passthrough git tag --list")
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use rtk::tracking::{passthrough_label, TimedExecution};
    ///
    /// let timer = TimedExecution::start();
    /// // ... execute streaming command ...
    /// let tracked = "git tag --list";
    /// timer.track_passthrough(tracked, &passthrough_label(tracked));
    /// ```
    pub fn track_passthrough(&self, original_cmd: &str, rtk_cmd: &str) {
        let elapsed_ms = self.start.elapsed().as_millis() as u64;
        // input_tokens=0, output_tokens=0 won't dilute savings statistics
        if let Ok(tracker) = Tracker::new() {
            let label = normalize_passthrough_label(rtk_cmd);
            let _ = tracker.record(original_cmd, &label, 0, 0, elapsed_ms);
        }
    }
}

/// The rtk_cmd for a run RTK passed through unfiltered: the command as tracked,
/// behind an `rtk:passthrough` prefix in place of `rtk`, so the row still reads
/// back as the words that ran.
pub fn passthrough_label(command: &str) -> String {
    format!("rtk:passthrough {command}")
}

/// Normalize older passthrough callers that supplied an ordinary `rtk` label.
/// Keep canonical and fallback labels intact so their command identity remains readable.
fn normalize_passthrough_label(rtk_cmd: &str) -> String {
    if rtk_cmd == "rtk:passthrough"
        || rtk_cmd.starts_with("rtk:passthrough ")
        || rtk_cmd.starts_with("rtk fallback:")
    {
        rtk_cmd.to_owned()
    } else if let Some(command) = rtk_cmd.strip_prefix("rtk ") {
        passthrough_label(command)
    } else {
        rtk_cmd.to_owned()
    }
}

/// Format OsString args for tracking display.
///
/// Converts each argument to UTF-8 (lossy) and joins them the way
/// [`display_args`](crate::core::shell::display_args) does, so a word with a
/// blank or a shell character reads back as one word.
///
/// # Examples
///
/// ```
/// use std::ffi::OsString;
/// use rtk::tracking::args_display;
///
/// let args = vec![OsString::from("status"), OsString::from("--short")];
/// assert_eq!(args_display(&args), "status --short");
/// ```
pub fn args_display(args: &[OsString]) -> String {
    let words: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
    crate::core::shell::display_args(&words)
}

#[cfg(test)]
mod command_label_tests {
    use super::*;

    /// The shapes that were putting the user's own words in the telemetry payload. Every one
    /// is a real `rtk_cmd` from a history database.
    #[test]
    fn a_label_never_carries_an_operand() {
        for (cmd, expected) in [
            ("rtk ls /usr/bin", "rtk ls"),
            (
                "rtk ls /tmp/claude-1000/-home-user-project/abc/scratchpad",
                "rtk ls",
            ),
            ("rtk curl https://mockhttp.org/robots.txt", "rtk curl"),
            ("rtk tree src/core", "rtk tree"),
            ("rtk wc src/main.rs", "rtk wc"),
            ("rtk ls --all=x", "rtk ls"),
            ("rtk grep some-secret-pattern", "rtk grep"),
            (
                "rtk:passthrough rg --column hello /tmp/x/test.txt",
                "rtk:passthrough rg",
            ),
            // The TOML filter path puts the user's whole command line after its own prefix.
            (
                "rtk:toml jq -r .data.repository.x /home/user/threads.json",
                "rtk:toml jq",
            ),
            ("rtk:toml du -sh /home/user/project", "rtk:toml du"),
            ("rtk:toml /tmp/rtk-pr --flag", "rtk:toml rtk-pr"),
        ] {
            assert_eq!(command_label(cmd), expected, "{cmd}");
        }
    }

    /// The granularity that makes the figure worth sending: a tool routing by its own
    /// subcommand keeps it, since that word is RTK's routing and not the user's.
    #[test]
    fn a_routed_subcommand_survives() {
        for (cmd, expected) in [
            (
                "rtk git log --oneline upstream/develop..HEAD",
                "rtk git log",
            ),
            ("rtk git status --porcelain", "rtk git status"),
            ("rtk git show HEAD:src/core/utils.rs", "rtk git show"),
            (
                "rtk gh issue comment 2493 --repo rtk-ai/rtk",
                "rtk gh issue",
            ),
            ("rtk cargo test --all", "rtk cargo test"),
            ("rtk ng build app", "rtk ng build"),
            ("rtk docker compose up", "rtk docker compose"),
            // A wrapper script and its bare name are the same tool.
            ("rtk ./gradlew build", "rtk gradlew build"),
            ("rtk gradlew build", "rtk gradlew build"),
        ] {
            assert_eq!(command_label(cmd), expected, "{cmd}");
        }
    }

    /// A router's third word is only kept when it is shaped like a subcommand, so a revision,
    /// a path or a flag in that position is still dropped.
    #[test]
    fn a_router_does_not_keep_an_operand_in_the_subcommand_slot() {
        for cmd in [
            "rtk git /home/user/repo",
            "rtk git --git-dir=/home/user/.git",
            "rtk git HEAD~3..HEAD",
            "rtk docker 'my image'",
            "rtk go https://example.com/pkg",
        ] {
            let label = command_label(cmd);
            assert_eq!(label.split_whitespace().count(), 2, "{cmd} -> {label}");
        }
    }

    /// `discover::rules` is the authority for the tools it describes: anything that declares
    /// subcommands there routes by them, so its label must keep the third word. This fails
    /// when a tool gains subcommands in that table and is not added here.
    #[test]
    fn command_label_matches_the_discover_rules() {
        for rule in crate::discover::rules::RULES {
            if rule.subcmd_savings.is_empty() && rule.subcmd_status.is_empty() {
                continue;
            }
            let Some(tool) = rule.rtk_cmd.split_whitespace().nth(1) else {
                continue;
            };
            assert!(
                SUBCOMMAND_ROUTERS.contains(&tool),
                "{} declares subcommands in discover::rules but is not a router here",
                rule.rtk_cmd
            );
            // And the subcommands it declares reach the label. A label carries one routing
            // word, so a two-word subcommand such as `bun pm ls` keeps its first -- coarser
            // than the table, never an argument.
            for (subcommand, _) in rule.subcmd_savings {
                let Some(first) = subcommand.split_whitespace().next() else {
                    continue;
                };
                let cmd = format!("rtk {tool} {subcommand} --some-flag /some/path");
                assert_eq!(command_label(&cmd), format!("rtk {tool} {first}"), "{cmd}");
            }
        }
    }

    #[test]
    fn a_degenerate_label_does_not_panic() {
        assert_eq!(command_label(""), "");
        assert_eq!(command_label("rtk"), "rtk");
        assert_eq!(command_label("   "), "");
        assert_eq!(command_label("rtk   git   log  "), "rtk git log");
    }

    /// The fallback stores a program path with an unsafe byte quoted. Its label is the one
    /// the bare spelling had, with no stray quote, and a blank inside the quotes is not a
    /// word boundary.
    #[test]
    fn a_quoted_program_labels_like_the_bare_one() {
        assert_eq!(
            command_label("rtk:toml '/home/josé/bin/make' all"),
            command_label("rtk:toml /home/josé/bin/make all")
        );
        assert_eq!(
            command_label("rtk:toml '/home/josé/bin/make' all"),
            "rtk:toml make"
        );
        assert_eq!(
            command_label("rtk:toml '/p/My Tools/run' x"),
            "rtk:toml run"
        );
        assert_eq!(command_label("rtk:toml 'it'\\''s' x"), "rtk:toml it's");
    }

    #[test]
    fn top_passthrough_groups_a_quoted_program_with_the_bare_one() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for cmd in [
            "./café.sh a",
            "'./café.sh' b",
            "'/p/My Tools/run' x",
            "git tag",
        ] {
            tracker
                .record(cmd, &format!("rtk fallback: {cmd}"), 0, 0, 1)
                .expect("Failed to record");
        }
        let top = tracker.top_passthrough(5).expect("Failed to query");
        assert_eq!(
            top,
            vec![
                ("café.sh".to_string(), 2),
                ("git".to_string(), 1),
                ("run".to_string(), 1),
            ]
        );
    }

    /// Rows written before quoting are a raw space-join and can hold a lone `'`. Read with
    /// shell rules, that quote would never close and the arguments would join the program
    /// word; those rows are split on whitespace, so no argument reaches telemetry.
    #[test]
    fn an_unbalanced_quote_in_an_old_row_leaks_no_argument() {
        assert_eq!(
            command_label("rtk:toml don't-run.sh --token s3cr3t deploy"),
            "rtk:toml don't-run.sh"
        );
        assert_eq!(
            command_label("rtk:toml it's.sh /home/alice/private.txt"),
            "rtk:toml it's.sh"
        );

        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        let cmd = "don't-run.sh --token s3cr3t deploy";
        tracker
            .record(cmd, &format!("rtk:toml {cmd}"), 0, 0, 1)
            .expect("Failed to record");
        let top = tracker.top_passthrough(5).expect("Failed to query");
        assert_eq!(top, vec![("don't-run.sh".to_string(), 1)]);
        let top = tracker.top_commands(5).expect("Failed to query");
        assert_eq!(top, vec!["don't-run.sh".to_string()]);
    }

    /// A Windows program path is quoted when stored, blanks and all. Only its file name
    /// reaches the label, and an older unquoted row keeps its separators to cut on.
    #[test]
    fn a_windows_program_path_labels_as_its_file_name() {
        let quoted = format!(
            "rtk:toml {}",
            crate::core::shell::display_args(&[r"C:\Users\Jane Doe\bin\make.exe", "all"])
        );
        assert_eq!(quoted, r"rtk:toml 'C:\Users\Jane Doe\bin\make.exe' all");
        assert_eq!(command_label(&quoted), "rtk:toml make.exe");
        assert_eq!(
            command_label(r"rtk:toml C:\Users\jane\bin\make.exe all"),
            "rtk:toml make.exe"
        );
    }

    /// An old row whose quotes happen to balance is still a raw join, not shell text: it
    /// does not read back as written, so it is split on whitespace.
    #[test]
    fn a_balanced_quote_in_an_old_row_leaks_no_argument() {
        let row = "rtk:toml it's.sh --token o'brien";
        assert_eq!(command_label(row), "rtk:toml it's.sh");
        assert_eq!(
            command_label(r"rtk:toml C:\tools\run.exe 'a'"),
            "rtk:toml run.exe"
        );

        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        let cmd = "it's.sh --token o'brien";
        tracker
            .record(cmd, &format!("rtk:toml {cmd}"), 0, 0, 1)
            .expect("Failed to record");
        let top = tracker.top_passthrough(5).expect("Failed to query");
        assert_eq!(top, vec![("it's.sh".to_string(), 1)]);
        let top = tracker.top_commands(5).expect("Failed to query");
        assert_eq!(top, vec!["it's.sh".to_string()]);
    }

    /// A program word shaped like an assignment is stored quoted, and reads back as one word.
    #[test]
    fn a_quoted_assignment_shaped_program_reads_back() {
        let row = crate::core::shell::display_command(&["FOO=1", "KEY=v", "a b"]);
        assert_eq!(row, "'FOO=1' KEY=v 'a b'");
        assert_eq!(stored_words(&row), vec!["FOO=1", "KEY=v", "a b"]);
        assert_eq!(stored_words("'time' ls"), vec!["time", "ls"]);
    }

    /// The first word is grouped in SQL, so a tool called with different arguments every
    /// time still ranks by all of its calls.
    #[test]
    fn top_passthrough_counts_a_tool_whose_lines_all_differ() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for i in 0..300 {
            let cmd = format!("curl https://x/{i}");
            tracker
                .record(&cmd, &format!("rtk fallback: {cmd}"), 0, 0, 1)
                .expect("Failed to record");
        }
        for tool in 0..5 {
            for _ in 0..40 {
                let cmd = format!("tool{tool} --same");
                tracker
                    .record(&cmd, &format!("rtk fallback: {cmd}"), 0, 0, 1)
                    .expect("Failed to record");
            }
        }
        let top = tracker.top_passthrough(3).expect("Failed to query");
        assert_eq!(
            top,
            vec![
                ("curl".to_string(), 300),
                ("tool0".to_string(), 40),
                ("tool1".to_string(), 40),
            ]
        );
    }

    /// The program spelling is accepted only where the program word sits; anywhere else a
    /// quoted `KEY=v` is not how the row was written, so the row is split on whitespace.
    #[test]
    fn only_the_program_word_may_carry_the_program_spelling() {
        assert_eq!(
            stored_words("rtk:toml 'KEY=v' x"),
            vec!["rtk:toml", "KEY=v", "x"]
        );
        assert_eq!(
            stored_words("rtk fallback: 'time' ls"),
            vec!["rtk", "fallback:", "time", "ls"]
        );
        assert_eq!(
            stored_words("rtk:toml x 'KEY=v'"),
            vec!["rtk:toml", "x", "'KEY=v'"]
        );
    }

    #[test]
    fn categorize_reads_a_row_with_its_quotes_removed() {
        assert_eq!(categorize_command("rtk git log 'a b'"), "git");
        assert_eq!(categorize_command("rtk:toml '/p/My Tools/run' x"), "other");
        assert_eq!(categorize_command("rtk"), "other");
        // A path-qualified program is categorised by its file name, as its label is.
        assert_eq!(categorize_command("rtk:toml /usr/local/bin/go build"), "go");
        assert_eq!(
            categorize_command("rtk:toml '/p/My Tools/cargo' x"),
            "cargo"
        );
    }

    /// A passthrough row keeps the words that ran, marker in front, so it reads back as
    /// written; with no arguments there is no stray space.
    #[test]
    fn a_passthrough_row_reads_back_as_written() {
        let tracked = crate::core::shell::with_args(
            "git diff",
            &crate::core::shell::display_args(&["a b", "--stat"]),
        );
        let row = passthrough_label(&tracked);
        assert_eq!(row, "rtk:passthrough git diff 'a b' --stat");
        assert_eq!(
            stored_words(&row),
            vec!["rtk:passthrough", "git", "diff", "a b", "--stat"]
        );
        assert_eq!(command_label(&row), "rtk:passthrough git diff");
        assert_eq!(categorize_command(&row), "git");

        let bare = passthrough_label(&crate::core::shell::with_args("git tag", ""));
        assert_eq!(bare, "rtk:passthrough git tag");
    }

    /// Rows are reduced to their tool before ranking, so a tool whose lines all differ
    /// still ranks by all of its calls.
    #[test]
    fn top_commands_counts_a_tool_whose_lines_all_differ() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for i in 0..300 {
            tracker
                .record("raw", &format!("rtk curl https://x/{i}"), 10, 5, 1)
                .expect("Failed to record");
        }
        for i in 0..5 {
            for _ in 0..40 {
                tracker
                    .record("raw", &format!("rtk git status p{i}"), 10, 5, 1)
                    .expect("Failed to record");
            }
        }
        let top = tracker.top_commands(5).expect("Failed to query");
        assert_eq!(top, vec!["curl", "git"]);
    }

    /// A row whose program word has no file name, such as a directory path, and a row with
    /// no program word at all are left out rather than reported as an empty tool.
    #[test]
    fn rows_without_a_tool_name_are_left_out() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for (original, rtk_cmd) in [
            ("./scripts/", "rtk:toml ./scripts/"),
            ("", "rtk"),
            ("git tag", "rtk git tag"),
        ] {
            tracker
                .record(original, rtk_cmd, 0, 0, 1)
                .expect("Failed to record");
        }
        let top = tracker.top_commands(5).expect("Failed to query");
        assert_eq!(top, vec!["git"]);
        let top = tracker.top_passthrough(5).expect("Failed to query");
        assert_eq!(top, vec![("git".to_string(), 1)]);
    }

    #[test]
    fn top_commands_reads_a_quoted_program_as_its_name() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for (rtk_cmd, times) in [
            ("rtk:toml './café.sh' a", 3),
            ("rtk:toml '/p/My Tools/run' x", 2),
            ("rtk git status", 1),
        ] {
            for _ in 0..times {
                tracker
                    .record("raw", rtk_cmd, 10, 5, 1)
                    .expect("Failed to record");
            }
        }
        let top = tracker.top_commands(5).expect("Failed to query");
        assert_eq!(top, vec!["café.sh", "run", "git"]);
    }

    /// The property the whole change exists for, asserted over every shape above at once: a
    /// label may not contain a character that only an argument brings.
    #[test]
    fn no_label_contains_argument_shaped_characters() {
        for cmd in [
            "rtk ls /usr/bin",
            "rtk curl https://mockhttp.org/robots.txt",
            "rtk:toml jq -r .x /home/user/f.json",
            "rtk git log --oneline upstream/develop..HEAD",
            "rtk ./gradlew build",
            "rtk grep user@example.com",
            "rtk read \"quoted path\"",
            "rtk wc ~/notes.txt",
        ] {
            let label = command_label(cmd);
            for bad in ['/', '=', '"', '\'', '@', '~'] {
                assert!(!label.contains(bad), "{cmd} -> {label} carries {bad:?}");
            }
            assert!(!label.contains(".."), "{cmd} -> {label}");
        }
    }
}

fn parse_stored_timestamp(ts: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.with_timezone(&Utc))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%dT%H:%M:%S").map(|dt| dt.and_utc())
        })
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S").map(|dt| dt.and_utc())
        })
        .ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_selection_preserves_timed_only_averages() {
        let tracker = Tracker::new_in_memory().unwrap();
        tracker
            .record("fixture", "rtk git status", 100, 20, 20)
            .unwrap();
        tracker
            .record("fixture", "rtk:passthrough", 100, 20, 900)
            .unwrap();
        let query = CommandQuery {
            filter: Some("passthrough".into()),
            limit: 0,
            ..Default::default()
        };
        let summary = tracker.get_summary_with_commands(None, &query).unwrap();
        assert_eq!((summary.total_input, summary.total_output), (200, 40));
        assert_eq!((summary.total_time_ms, summary.avg_time_ms), (20, 20));
        assert_eq!(summary.by_command.len(), 1);
        assert_eq!(summary.by_command[0].4, 0);
    }

    #[test]
    fn signed_summary_keeps_output_and_excludes_passthrough_timing() {
        let tracker = Tracker::new_in_memory().unwrap();
        tracker
            .record("fixture", "rtk git status", 100, 140, 20)
            .unwrap();
        tracker
            .record("fixture", "rtk:passthrough", 10, 30, 900)
            .unwrap();
        let summary = tracker.get_summary().unwrap();
        assert_eq!(
            (
                summary.total_input,
                summary.total_output,
                summary.total_saved
            ),
            (110, 170, -60)
        );
        assert_eq!((summary.total_time_ms, summary.avg_time_ms), (20, 20));
        let passthrough = summary
            .by_command
            .iter()
            .find(|row| row.0 == "rtk:passthrough")
            .unwrap();
        assert_eq!((passthrough.2, passthrough.4), (-20, 0));
    }

    use super::*;
    use crate::core::db::testing::{
        application_id, enable_wal, failing_step, spawn_waiter, user_version,
    };
    use crate::core::db::{schema_object_exists, table_exists};
    use crate::core::test_isolation;

    #[test]
    fn command_query_defaults_allow_automatic_dashboard_only_when_unmodified() {
        assert!(CommandQuery::default().is_default());
        for query in [
            CommandQuery {
                sort: CommandSort::Count,
                ..Default::default()
            },
            CommandQuery {
                reverse: true,
                ..Default::default()
            },
            CommandQuery {
                limit: 0,
                ..Default::default()
            },
            CommandQuery {
                filter: Some("git".into()),
                ..Default::default()
            },
            CommandQuery {
                exclude: Some("git".into()),
                ..Default::default()
            },
        ] {
            assert!(!query.is_default());
        }
    }

    #[test]
    fn signed_periods_preserve_input_eligibility_boundary() {
        let tracker = Tracker::new_in_memory().unwrap();
        tracker
            .record("eligible", "rtk eligible", 7500, 7600, 5)
            .unwrap();
        tracker
            .record("oversized", "rtk oversized", 7501, 0, 20)
            .unwrap();
        let summary = tracker.get_summary().unwrap();
        assert_eq!(summary.total_commands, 1);
        assert_eq!(summary.total_saved, -100);
        assert_eq!(summary.oversized_excluded, 1);
        for (commands, input, saved) in [
            {
                let row = &tracker.get_all_days().unwrap()[0];
                (row.commands, row.input_tokens, row.saved_tokens)
            },
            {
                let row = &tracker.get_by_week().unwrap()[0];
                (row.commands, row.input_tokens, row.saved_tokens)
            },
            {
                let row = &tracker.get_by_month().unwrap()[0];
                (row.commands, row.input_tokens, row.saved_tokens)
            },
        ] {
            assert_eq!(commands, 1);
            assert_eq!(input, 7500);
            assert_eq!(saved, -100);
        }
    }

    // Fixed timestamps bypass record(), which uses the wall clock and prunes old
    // rows. The in-memory tracker still creates the real production schema.
    fn insert_weekly_command(
        tracker: &Tracker,
        timestamp: &str,
        project_path: &str,
        rtk_cmd: &str,
        input: i64,
        output: i64,
        exec_time_ms: i64,
    ) {
        let saved = input - output;
        let savings_pct = if input > 0 {
            saved as f64 / input as f64 * 100.0
        } else {
            0.0
        };
        tracker
            .conn
            .execute(
                "INSERT INTO commands (timestamp, original_cmd, rtk_cmd, project_path,
                 input_tokens, output_tokens, saved_tokens, savings_pct, exec_time_ms)
                 VALUES (?1, 'fixture command', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    timestamp,
                    rtk_cmd,
                    project_path,
                    input,
                    output,
                    saved,
                    savings_pct,
                    exec_time_ms
                ],
            )
            .expect("Failed to insert weekly command fixture");
    }

    #[test]
    fn meta_use_is_counted_per_command() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        assert_eq!(tracker.meta_use_count("gain").expect("count"), 0);
        for name in ["gain", "gain", "init"] {
            tracker.record_meta_use(name).expect("Failed to record");
        }
        assert_eq!(tracker.meta_use_count("gain").expect("count"), 2);
        assert_eq!(tracker.meta_use_count("init").expect("count"), 1);
        assert_eq!(tracker.meta_use_count("discover").expect("count"), 0);
    }

    fn failing_meta_command() -> Result<()> {
        let _counted = MetaUse(Some("verify"));
        anyhow::bail!("the command failed")
    }

    #[test]
    fn a_meta_command_that_fails_is_still_counted() {
        let dir = test_isolation::tempdir();
        let db_path = dir.path().join("history.db");
        user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
            drop(MetaUse(Some("verify")));
            assert!(!db_path.exists());
            let tracker = Tracker::new().expect("create the database");
            assert!(failing_meta_command().is_err());
            drop(MetaUse(None));
            assert_eq!(tracker.meta_use_count("verify").expect("count"), 1);
            assert_eq!(tracker.meta_use_count("gain").expect("count"), 0);
        });
    }

    #[test]
    fn meta_use_stays_out_of_the_attribution_reports() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker.record_meta_use("gain").expect("Failed to record");
        for kind in ["method", "rule", "pipeline", "pipeline-slice", "task"] {
            assert!(
                tracker.attribution(kind, 30).expect("query").is_empty(),
                "{kind} report lists a meta command"
            );
        }
        assert_eq!(tracker.commands_total().expect("count"), 0);
    }

    #[test]
    fn attribution_entries_list_every_site_and_kind() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for _ in 0..2 {
            tracker
                .record_attribution("hook", "method", "cap", 1000, 300)
                .expect("record");
        }
        tracker
            .record_attribution("shadow", "rule", "my rule", 50, 40)
            .expect("record");
        let entries = tracker.attribution_entries(30).expect("query");
        assert_eq!(
            entries,
            vec![
                AttributionEntry {
                    site: "hook".into(),
                    kind: "method".into(),
                    name: "cap".into(),
                    calls: 2,
                    tokens_in: 2000,
                    tokens_out: 600,
                },
                AttributionEntry {
                    site: "shadow".into(),
                    kind: "rule".into(),
                    name: "my rule".into(),
                    calls: 1,
                    tokens_in: 50,
                    tokens_out: 40,
                },
            ]
        );
    }

    #[test]
    fn attribution_entries_leave_out_days_before_the_window() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .conn
            .execute(
                "INSERT INTO engine_attribution (day, site, kind, name, calls, tokens_in, tokens_out)
                 VALUES ('2001-01-01', 'hook', 'method', 'cap', 9, 9, 9)",
                [],
            )
            .expect("seed an old row");
        assert!(tracker.attribution_entries(30).expect("query").is_empty());
    }

    #[test]
    fn hook_decisions_are_counted_per_outcome() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for (id, outcome) in [
            ("toolu_1", HookOutcome::Allow),
            ("toolu_2", HookOutcome::Allow),
            ("toolu_3", HookOutcome::Defer),
        ] {
            tracker
                .record_hook_decision("s", id, "", "ls", outcome, None, "0")
                .expect("record");
        }
        tracker
            .conn
            .execute(
                "INSERT INTO hook_decisions (timestamp, session_id, tool_use_id, raw_cmd, decision, rtk_version)
                 VALUES (?1, 's', 'toolu_4', 'ls', 'from-a-later-version', '0')",
                params![Utc::now().to_rfc3339()],
            )
            .expect("seed an unknown outcome");
        let since = Utc::now() - chrono::Duration::days(1);
        assert_eq!(
            tracker.hook_decision_counts(since).expect("query"),
            vec![("allow", 2), ("defer", 1)]
        );
        let later = Utc::now() + chrono::Duration::days(1);
        assert!(
            tracker
                .hook_decision_counts(later)
                .expect("query")
                .is_empty()
        );
    }

    #[test]
    fn deferred_hook_commands_are_the_newest_deferred_rows() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for (id, cmd, outcome) in [
            ("toolu_1", "htop", HookOutcome::Defer),
            ("toolu_2", "git status", HookOutcome::Allow),
            ("toolu_3", "echo $(date)", HookOutcome::Defer),
            ("toolu_4", "rm -rf x", HookOutcome::Deny),
        ] {
            tracker
                .record_hook_decision("s", id, "", cmd, outcome, None, "0")
                .expect("record");
        }
        let since = Utc::now() - chrono::Duration::days(1);
        assert_eq!(
            tracker.deferred_hook_commands(since, 10).expect("query"),
            ["echo $(date)", "htop"]
        );
        assert_eq!(
            tracker.deferred_hook_commands(since, 1).expect("query"),
            ["echo $(date)"]
        );
        let later = Utc::now() + chrono::Duration::days(1);
        assert!(
            tracker
                .deferred_hook_commands(later, 10)
                .expect("query")
                .is_empty()
        );
    }

    #[test]
    fn parse_failure_commands_are_counted_per_command_and_result() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for (cmd, succeeded) in [
            ("pnpm list", true),
            ("pnpm list", true),
            ("pnpm list", false),
            ("awk x", true),
        ] {
            tracker
                .record_parse_failure(cmd, "bad output", succeeded)
                .expect("record");
        }
        let since = Utc::now() - chrono::Duration::days(1);
        assert_eq!(
            tracker.parse_failure_commands(since).expect("query"),
            vec![
                ("awk x".to_string(), true, 1),
                ("pnpm list".to_string(), false, 1),
                ("pnpm list".to_string(), true, 2),
            ]
        );
        let later = Utc::now() + chrono::Duration::days(1);
        assert!(
            tracker
                .parse_failure_commands(later)
                .expect("query")
                .is_empty()
        );
    }

    #[test]
    fn tool_usage_adds_up_every_call_of_a_tool() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .record("git status", "rtk git status", 100, 20, 5)
            .expect("record");
        tracker
            .record("git log -5", "rtk git log -5", 300, 100, 7)
            .expect("record");
        tracker
            .record("/opt/bin/make all", "rtk:toml /opt/bin/make all", 50, 40, 1)
            .expect("record");
        tracker
            .record("make test", "rtk fallback: make test", 0, 0, 3)
            .expect("record");
        tracker
            .record("'my tool' run", "rtk fallback: 'my tool' run", 0, 0, 2)
            .expect("record");
        let since = Utc::now() - chrono::Duration::days(1);
        assert_eq!(
            tracker.tool_usage_since(since).expect("query"),
            vec![
                ToolUsage {
                    tool: "git".into(),
                    calls: 2,
                    tokens_in: 400,
                    tokens_out: 120,
                    exec_ms: 12,
                },
                ToolUsage {
                    tool: "make".into(),
                    calls: 2,
                    tokens_in: 50,
                    tokens_out: 40,
                    exec_ms: 4,
                },
                ToolUsage {
                    tool: "my tool".into(),
                    calls: 1,
                    tokens_in: 0,
                    tokens_out: 0,
                    exec_ms: 2,
                },
            ]
        );
        assert_eq!(
            tracker.top_commands(5).expect("query"),
            ["git", "make", "my tool"]
        );
        let later = Utc::now() + chrono::Duration::days(1);
        assert!(tracker.tool_usage_since(later).expect("query").is_empty());
    }

    #[test]
    fn parse_stored_timestamp_reads_what_record_writes() {
        let written = Utc::now().to_rfc3339();
        let parsed = parse_stored_timestamp(&written).expect("rfc3339 timestamp");
        assert_eq!(parsed.to_rfc3339(), written);
        assert_eq!(
            parse_stored_timestamp("2026-11-01T20:13:04.981917+00:00")
                .expect("fractional seconds and offset")
                .to_rfc3339(),
            "2026-11-01T20:13:04.981917+00:00"
        );
        assert_eq!(
            parse_stored_timestamp("2026-11-01T22:13:04+02:00")
                .expect("non-utc offset")
                .to_rfc3339(),
            "2026-11-01T20:13:04+00:00"
        );
    }

    #[test]
    fn parse_stored_timestamp_keeps_the_legacy_formats() {
        for legacy in ["2026-11-01T20:13:04", "2026-11-01 20:13:04"] {
            assert_eq!(
                parse_stored_timestamp(legacy)
                    .expect("legacy timestamp")
                    .to_rfc3339(),
                "2026-11-01T20:13:04+00:00"
            );
        }
        assert!(parse_stored_timestamp("not a timestamp").is_none());
    }

    #[test]
    fn first_seen_days_counts_from_the_oldest_recorded_command() {
        let tracker = Tracker::new_in_memory().expect("in-memory tracker");
        assert_eq!(tracker.first_seen_days().expect("empty db"), 0);
        let oldest = (Utc::now() - chrono::Duration::days(17)).to_rfc3339();
        insert_weekly_command(&tracker, &oldest, "/p", "rtk git status", 100, 10, 1);
        insert_weekly_command(
            &tracker,
            &Utc::now().to_rfc3339(),
            "/p",
            "rtk ls",
            100,
            10,
            1,
        );
        assert_eq!(tracker.first_seen_days().expect("first seen"), 17);
    }

    #[test]
    fn test_get_by_week_groups_all_weekdays_monday_through_sunday() {
        for dates in [
            [
                "2026-09-28",
                "2026-09-29",
                "2026-09-30",
                "2026-10-01",
                "2026-10-02",
                "2026-10-03",
                "2026-10-04",
            ],
            // ISO week 2020-W53 crosses the calendar-year boundary.
            [
                "2020-12-28",
                "2020-12-29",
                "2020-12-30",
                "2020-12-31",
                "2021-01-01",
                "2021-01-02",
                "2021-01-03",
            ],
            // The leap day belongs to the same Monday-to-Sunday week.
            [
                "2024-02-26",
                "2024-02-27",
                "2024-02-28",
                "2024-02-29",
                "2024-03-01",
                "2024-03-02",
                "2024-03-03",
            ],
        ] {
            let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
            for date in dates {
                insert_weekly_command(
                    &tracker,
                    &format!("{date}T12:00:00Z"),
                    "",
                    "rtk git status",
                    100,
                    25,
                    10,
                );
            }

            let weeks = tracker.get_by_week().expect("Failed to get weeks");
            assert_eq!(
                weeks.len(),
                1,
                "All seven dates must share a week: {dates:?}"
            );
            let week = &weeks[0];
            assert_eq!(week.week_start, dates[0]);
            assert_eq!(week.week_end, dates[6]);
            assert_eq!(week.commands, 7);
            assert_eq!(week.input_tokens, 700);
            assert_eq!(week.output_tokens, 175);
            assert_eq!(week.saved_tokens, 525);
        }
    }

    #[test]
    fn test_get_by_week_sunday_monday_boundaries_are_chronological() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        // Deliberately insert out of order, one second either side of both
        // boundaries of the week beginning 2026-09-28.
        for (timestamp, input) in [
            ("2026-10-05T00:00:00Z", 40),
            ("2026-09-28T00:00:00Z", 20),
            ("2026-10-04T23:59:59Z", 30),
            ("2026-09-27T23:59:59Z", 10),
        ] {
            insert_weekly_command(&tracker, timestamp, "", "rtk git status", input, 1, input);
        }

        let weeks = tracker.get_by_week().expect("Failed to get weeks");
        let actual: Vec<_> = weeks
            .iter()
            .map(|week| {
                (
                    week.week_start.as_str(),
                    week.week_end.as_str(),
                    week.commands,
                    week.input_tokens,
                    week.total_time_ms,
                )
            })
            .collect();
        assert_eq!(
            actual,
            vec![
                ("2026-09-21", "2026-09-27", 1, 10, 10),
                ("2026-09-28", "2026-10-04", 2, 50, 50),
                ("2026-10-05", "2026-10-11", 1, 40, 40),
            ]
        );
    }

    #[test]
    fn test_get_by_week_aggregates_weighted_savings_and_execution_time() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for (timestamp, command, input, output, time) in [
            ("2026-09-28T09:00:00Z", "rtk git status", 900, 90, 101),
            ("2026-10-02T12:00:00Z", "rtk ls", 100, 90, 202),
            ("2026-10-04T23:59:59Z", "rtk proxy true", 0, 0, 8),
        ] {
            insert_weekly_command(&tracker, timestamp, "", command, input, output, time);
        }

        let weeks = tracker.get_by_week().expect("Failed to get weeks");
        assert_eq!(weeks.len(), 1);
        let week = &weeks[0];
        assert_eq!(week.commands, 3);
        assert_eq!(week.input_tokens, 1000);
        assert_eq!(week.output_tokens, 180);
        assert_eq!(week.saved_tokens, 820);
        // A mean of the individual rates (90%, 10%, 0%) would be incorrect.
        assert!((week.savings_pct - 82.0).abs() < 1e-9);
        assert_eq!(week.total_time_ms, 303);
        assert_eq!(week.avg_time_ms, 151);
        assert_eq!(week.timed_commands, 2);
    }

    #[test]
    fn test_get_by_week_zero_input_has_zero_savings_rate() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for (timestamp, time) in [("2026-09-28T00:00:00Z", 7), ("2026-10-04T23:59:59Z", 12)] {
            insert_weekly_command(&tracker, timestamp, "", "rtk proxy true", 0, 0, time);
        }

        let weeks = tracker.get_by_week().expect("Failed to get weeks");
        assert_eq!(weeks.len(), 1);
        let week = &weeks[0];
        assert_eq!(week.commands, 2);
        assert_eq!(week.input_tokens, 0);
        assert_eq!(week.output_tokens, 0);
        assert_eq!(week.saved_tokens, 0);
        assert_eq!(week.savings_pct, 0.0);
        assert_eq!(week.total_time_ms, 0);
        assert_eq!(week.avg_time_ms, 0);
        assert_eq!(week.timed_commands, 0);
    }

    #[test]
    fn test_get_by_week_project_filter_includes_exact_and_child_not_sibling() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        let project = PathBuf::from("projects").join("demo");
        let child = project.join("child");
        let sibling = PathBuf::from("projects").join("demo-sibling");
        let unrelated = PathBuf::from("elsewhere");
        for (path, input, output, time) in [
            (&project, 100, 20, 10),
            (&child, 200, 50, 20),
            (&sibling, 400, 0, 40),
            (&unrelated, 800, 0, 80),
        ] {
            insert_weekly_command(
                &tracker,
                "2026-09-28T12:00:00Z",
                &path.to_string_lossy(),
                "rtk git status",
                input,
                output,
                time,
            );
        }

        let weeks = tracker
            .get_by_week_filtered(Some(&project.to_string_lossy()))
            .expect("Failed to get project weeks");
        assert_eq!(weeks.len(), 1);
        let week = &weeks[0];
        assert_eq!(week.week_start, "2026-09-28");
        assert_eq!(week.week_end, "2026-10-04");
        assert_eq!(week.commands, 2);
        assert_eq!(week.input_tokens, 300);
        assert_eq!(week.output_tokens, 70);
        assert_eq!(week.saved_tokens, 230);
        assert!((week.savings_pct - 230.0 / 300.0 * 100.0).abs() < 1e-9);
        assert_eq!(week.total_time_ms, 30);
        assert_eq!(week.avg_time_ms, 15);
        assert_eq!(
            tracker.get_by_week().expect("Failed to get all weeks")[0].commands,
            4
        );
        assert!(
            tracker
                .get_by_week_filtered(Some("missing-project"))
                .expect("Failed to query missing project")
                .is_empty()
        );
    }

    #[test]
    fn monday_week_join_preserves_input_eligibility_boundary() {
        let tracker = Tracker::new_in_memory().unwrap();
        insert_weekly_command(
            &tracker,
            "2026-09-28T12:00:00Z",
            "",
            "rtk eligible",
            7500,
            1500,
            5,
        );
        insert_weekly_command(
            &tracker,
            "2026-10-04T23:59:59Z",
            "",
            "rtk oversized",
            7501,
            0,
            20,
        );
        let weeks = tracker.get_by_week().unwrap();
        assert_eq!(weeks.len(), 1);
        assert_eq!(weeks[0].week_start, "2026-09-28");
        assert_eq!(weeks[0].week_end, "2026-10-04");
        assert_eq!(weeks[0].commands, 1);
        assert_eq!(weeks[0].input_tokens, 7500);
        assert_eq!(weeks[0].saved_tokens, 6000);
        assert_eq!(weeks[0].total_time_ms, 5);
    }

    #[test]
    fn test_get_by_week_empty_database() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        assert!(
            tracker
                .get_by_week()
                .expect("Failed to get weeks")
                .is_empty()
        );
        assert!(
            tracker
                .get_by_week_filtered(Some("project"))
                .expect("Failed to get project weeks")
                .is_empty()
        );
    }

    // 1. estimate_tokens — verify ~4 chars/token ratio
    #[test]
    fn repeated_recall_events_charge_actual_output() {
        let tracker = Tracker::new_in_memory().expect("tracker");
        tracker
            .record("cmd", "rtk cmd", 100, 20, 1)
            .expect("command");
        tracker
            .record_recall_event(240, None, None)
            .expect("first read");
        tracker
            .record_recall_event(240, None, None)
            .expect("repeat read");
        tracker
            .record_recall_event(0, None, None)
            .expect("empty match");
        let accounting = tracker.output_accounting(None).expect("accounting");
        assert_eq!(accounting.recall_events, 3);
        assert_eq!(accounting.initial_input_tokens, 100);
        assert_eq!(accounting.initial_output_tokens, 20);
        assert_eq!(accounting.unattributed_recall_events, 3);
        assert_eq!(accounting.retrieved_output_tokens, 120);
        assert!(!accounting.measurement_complete);
        let events = tracker.recall_event_history(100, None).expect("events");
        assert_eq!(events.len(), 3);
        assert_ne!(events[0].event_id, events[1].event_id);
        tracker.reset_all().expect("reset");
        assert_eq!(
            tracker
                .output_accounting(None)
                .expect("reset stats")
                .recall_events,
            0
        );
    }

    #[test]
    fn version_three_tracking_upgrades_accounting_without_replaying_initial() {
        let conn = Connection::open_in_memory().expect("db");
        migrate_initial(&conn).expect("initial");
        migrate_engine_tables(&conn).expect("engine");
        conn.execute_batch(
            "INSERT INTO commands (timestamp, original_cmd, rtk_cmd,
            input_tokens, output_tokens, saved_tokens, savings_pct)
            VALUES ('2026-11-18', 'cmd', 'rtk cmd', 100, 20, 80, 80);",
        )
        .expect("legacy row");
        conn.pragma_update(None, "user_version", SchemaVersion::InitialRecheck.number())
            .expect("stamp");
        for _ in 0..2 {
            run_schema_migrations(&conn, MigrationMode::GatedByVersion).expect("upgrade");
            let (count, attributed): (i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*), COUNT(invocation_id) FROM commands",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("rows");
            assert_eq!((count, attributed), (1, 0));
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM recall_events", [], |row| row
                    .get::<_, i64>(0))
                    .expect("events"),
                0
            );
        }
    }

    #[test]
    fn migration_keeps_legacy_rows_unattributed_and_is_idempotent() {
        let conn = Connection::open_in_memory().expect("db");
        conn.execute_batch("CREATE TABLE commands (
            id INTEGER PRIMARY KEY, timestamp TEXT NOT NULL, original_cmd TEXT NOT NULL,
            rtk_cmd TEXT NOT NULL, input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
            saved_tokens INTEGER NOT NULL, savings_pct REAL NOT NULL);
            INSERT INTO commands VALUES (1, '2026-10-12T00:00:00Z', 'cmd', 'rtk cmd', 100, 20, 80, 80);
            PRAGMA user_version = 1;").expect("legacy schema");
        run_schema_migrations(&conn, MigrationMode::Always).expect("migrate");
        run_schema_migrations(&conn, MigrationMode::Always).expect("repeat migration");
        let tracker = Tracker {
            conn: Db { conn, behind: None },
            history_days: DEFAULT_HISTORY_DAYS,
        };
        let row = tracker
            .invocation_history(100, None)
            .expect("history")
            .remove(0);
        assert_eq!(row.saved_tokens, 80);
        assert!(row.invocation_id.is_none());
        assert_eq!(
            tracker
                .output_accounting(None)
                .expect("accounting")
                .commands_without_invocation_id,
            1
        );
    }

    #[test]
    fn only_recall_events_without_a_source_invocation_count_as_unattributed() {
        let tracker = Tracker::new_in_memory().expect("tracker");
        tracker
            .record_recall_event(4, Some("source-invocation"), None)
            .expect("sourced event");
        tracker
            .record_recall_event(4, None, None)
            .expect("unsourced event");
        let accounting = tracker.output_accounting(None).expect("accounting");
        assert_eq!(accounting.recall_events, 2);
        assert_eq!(accounting.unattributed_recall_events, 1);
    }

    #[test]
    fn invocation_history_orders_by_timestamp_before_id() {
        let tracker = Tracker::new_in_memory().expect("tracker");
        tracker
            .conn
            .execute_batch(
                "INSERT INTO commands (id, timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens, saved_tokens, savings_pct)
                 VALUES (1, '2026-11-19T00:00:00+00:00', 'middle', 'rtk middle', 10, 2, 8, 80),
                        (2, '2026-11-20T00:00:00+00:00', 'newest', 'rtk newest', 10, 2, 8, 80),
                        (3, '2026-11-18T00:00:00+00:00', 'oldest', 'rtk oldest', 10, 2, 8, 80);",
            )
            .expect("seed commands");
        let ids: Vec<i64> = tracker
            .invocation_history(10, None)
            .expect("history")
            .iter()
            .map(|row| row.id)
            .collect();
        // Neither id order nor its reverse gives this sequence.
        assert_eq!(
            ids,
            [2, 1, 3],
            "the newest timestamp comes first, whatever its id"
        );
    }

    #[test]
    fn recall_event_history_orders_by_timestamp_before_insertion() {
        let tracker = Tracker::new_in_memory().expect("tracker");
        tracker
            .conn
            .execute_batch(
                "INSERT INTO recall_events (event_id, timestamp, emitted_bytes, output_tokens)
                 VALUES ('middle', '2026-11-19T00:00:00+00:00', 4, 1),
                        ('newest', '2026-11-20T00:00:00+00:00', 4, 1),
                        ('oldest', '2026-11-18T00:00:00+00:00', 4, 1);",
            )
            .expect("seed recall events");
        let ids: Vec<String> = tracker
            .recall_event_history(10, None)
            .expect("history")
            .into_iter()
            .map(|row| row.event_id)
            .collect();
        // Neither insertion order nor its reverse gives this sequence.
        assert_eq!(ids, ["newest", "middle", "oldest"]);
    }

    #[test]
    fn history_limits_both_lists_and_breaks_timestamp_ties_newest_first() {
        let tracker = Tracker::new_in_memory().expect("tracker");
        tracker.conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 1002)
             INSERT INTO commands (id, timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens, saved_tokens, savings_pct)
             SELECT i, '2026-11-18', 'cmd', 'rtk cmd', 10, 2, 8, 80 FROM n ORDER BY i;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 1002)
             INSERT INTO recall_events (event_id, timestamp, emitted_bytes, output_tokens)
             SELECT CAST(i AS TEXT), '2026-11-18', 8, 2 FROM n ORDER BY i;"
        ).expect("seed history");
        let commands = tracker.invocation_history(5000, None).expect("commands");
        assert_eq!(commands.len(), 1000);
        assert_eq!((commands[0].id, commands[1].id), (1002, 1001));
        let events = tracker.recall_event_history(5000, None).expect("recalls");
        assert_eq!(events.len(), 1000);
        assert_eq!(
            (events[0].event_id.as_str(), events[1].event_id.as_str()),
            ("1002", "1001")
        );
    }

    #[test]
    fn test_estimate_tokens() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1); // 4 chars = 1 token
        assert_eq!(estimate_tokens("abcde"), 2); // 5 chars = ceil(1.25) = 2
        assert_eq!(estimate_tokens("a"), 1); // 1 char = ceil(0.25) = 1
        assert_eq!(estimate_tokens("12345678"), 2); // 8 chars = 2 tokens
    }

    // 2. args_display — format OsString vec
    #[test]
    fn test_args_display() {
        let args = vec![OsString::from("status"), OsString::from("--short")];
        assert_eq!(args_display(&args), "status --short");
        assert_eq!(args_display(&[]), "");

        let single = vec![OsString::from("log")];
        assert_eq!(args_display(&single), "log");

        let quoted = vec![
            OsString::from("-m"),
            OsString::from("a b"),
            OsString::from("foo()"),
        ];
        assert_eq!(args_display(&quoted), "-m 'a b' 'foo()'");
    }

    // 3. Tracker::record + get_recent — round-trip DB
    #[cfg(feature = "engine")]
    #[test]
    fn test_attribution_upserts_and_aggregates() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .record_attribution("hook", "method", "cap", 1000, 300)
            .expect("first write");
        tracker
            .record_attribution("hook", "method", "cap", 500, 100)
            .expect("upsert");
        tracker
            .record_attribution("hook", "rule", "builtin tool_result format=term", 1000, 300)
            .expect("rule row");

        let methods = tracker.attribution("method", 7).expect("query");
        assert_eq!(methods.len(), 1);
        assert_eq!(methods[0].name, "cap");
        assert_eq!(methods[0].calls, 2);
        assert_eq!(methods[0].tokens_in, 1500);
        assert_eq!(methods[0].saved(), 1100);

        let rules = tracker.attribution("rule", 7).expect("query");
        assert_eq!(rules.len(), 1);
        assert!(
            tracker
                .attribution("recovery", 7)
                .expect("query")
                .is_empty()
        );
    }

    #[test]
    fn test_tracker_record_and_recent() {
        // In-memory: isolated per-test DB, immune to the shared on-disk DB's
        // cross-test races under parallel `cargo test` (see get_recent(N) racing
        // against concurrent inserts from other tests hitting the same file).
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");

        let test_cmd = "rtk git status test";

        tracker
            .record("git status", test_cmd, 100, 20, 50)
            .expect("Failed to record");

        let recent = tracker.get_recent(10).expect("Failed to get recent");

        // Find our specific test record
        let test_record = recent
            .iter()
            .find(|r| r.rtk_cmd == test_cmd)
            .expect("Test record not found in recent commands");

        assert_eq!(test_record.saved_tokens, 80);
        assert_eq!(test_record.savings_pct, 80.0);
    }

    /// The headline family (summary + period tables) excludes rows whose
    /// input exceeds what the agent would have ingested; the diagnostic
    /// listings keep them, and the exclusion is counted so it can be shown.
    #[test]
    fn oversized_rows_leave_the_headline_but_stay_diagnosable() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");

        tracker
            .record("ls", "rtk ls", 1_000, 500, 5)
            .expect("Failed to record normal row");
        tracker
            .record("cat huge.log", "rtk cat huge.log", 1_000_000, 100, 5)
            .expect("Failed to record oversized row");

        let summary = tracker.get_summary().expect("Failed to get summary");
        assert_eq!(summary.oversized_excluded, 1);
        assert_eq!(summary.total_commands, 1);
        assert_eq!(summary.total_input, 1_000);
        assert!(
            (summary.avg_savings_pct - 50.0).abs() < 0.01,
            "headline must be the capped rate, got {}",
            summary.avg_savings_pct
        );

        let days = tracker
            .get_all_days_filtered(None)
            .expect("Failed to get days");
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].input_tokens, 1_000, "period tables use the cap too");

        let diagnosable = summary
            .by_command
            .iter()
            .any(|(cmd, _, saved, _, _)| cmd == "rtk cat huge.log" && *saved > 900_000);
        assert!(
            diagnosable,
            "the oversized row must stay visible in by_command: {:?}",
            summary.by_command
        );
    }

    // 4. track_passthrough doesn't dilute stats (input=0, output=0)
    #[test]
    fn test_track_passthrough_no_dilution() {
        // In-memory: isolated per-test DB, see test_tracker_record_and_recent.
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");

        let cmd1 = "rtk cmd1_test";
        let cmd2 = "rtk cmd2_passthrough_test";

        // Record one real command with 80% savings
        tracker
            .record("cmd1", cmd1, 1000, 200, 10)
            .expect("Failed to record cmd1");

        // Record passthrough (0, 0)
        tracker
            .record("cmd2", cmd2, 0, 0, 5)
            .expect("Failed to record passthrough");

        // Verify both records exist in recent history
        let recent = tracker.get_recent(20).expect("Failed to get recent");

        let record1 = recent
            .iter()
            .find(|r| r.rtk_cmd == cmd1)
            .expect("cmd1 record not found");
        let record2 = recent
            .iter()
            .find(|r| r.rtk_cmd == cmd2)
            .expect("passthrough record not found");

        // Verify cmd1 has 80% savings
        assert_eq!(record1.saved_tokens, 800);
        assert_eq!(record1.savings_pct, 80.0);

        // Verify passthrough has 0% savings
        assert_eq!(record2.saved_tokens, 0);
        assert_eq!(record2.savings_pct, 0.0);

        // This validates that passthrough (0 input, 0 output) doesn't dilute stats
        // because the savings calculation is correct for both cases
    }

    // record() must reflect a REGRESSION (output larger than the wrapped command's)
    // as a negative saving, not saturate it to 0 and report a fake "0% — did nothing".
    #[test]
    fn test_record_reflects_worsening_not_zero() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        // Emitted 150 tokens where plain git emitted 100: a real regression.
        tracker
            .record("cmd", "rtk cmd worse", 100, 150, 5)
            .expect("Failed to record worsening command");

        // The DB stores the honest negative saving (isolated in-memory DB, one row).
        assert_eq!(
            tracker.total_tokens_saved().expect("sum saved"),
            -50,
            "worsening must be stored as a negative saving, not saturated to 0"
        );

        // The per-command savings_pct is negative, not the old fake 0%.
        let recent = tracker.get_recent(10).expect("Failed to get recent");
        let rec = recent
            .iter()
            .find(|r| r.rtk_cmd == "rtk cmd worse")
            .expect("worsening record not found");
        assert!(
            (rec.savings_pct - (-50.0)).abs() < 1e-9,
            "expected -50% savings, got {}",
            rec.savings_pct
        );

        // Aggregate telemetry and gain both retain the same negative net saving.
        assert!(
            tracker.overall_savings_pct().expect("overall pct") < 0.0,
            "overall savings must be negative for a net regression"
        );
        let summary = tracker.get_summary().expect("summary");
        assert_eq!(
            summary.total_saved, -50,
            "gain and telemetry must agree on the signed total"
        );
    }

    #[test]
    fn test_signed_net_savings_across_readers() {
        let tracker = Tracker::new_in_memory().expect("create tracker");
        tracker
            .record("cmd", "rtk mixed", 100, 50, 5)
            .expect("saving");
        tracker
            .record("cmd", "rtk mixed", 100, 200, 7)
            .expect("regression");
        let summary = tracker.get_summary().expect("summary");
        assert_eq!(summary.total_saved, -50);
        assert_eq!(summary.avg_savings_pct, -25.0);
        assert_eq!(summary.by_command[0].2, -50);
        assert_eq!(summary.by_command[0].3, -25.0);
        assert_eq!(summary.by_day[0].1, -50);
        assert_eq!(tracker.get_all_days().expect("daily")[0].saved_tokens, -50);
        assert_eq!(tracker.get_by_week().expect("weekly")[0].saved_tokens, -50);
        assert_eq!(
            tracker.get_by_month().expect("monthly")[0].saved_tokens,
            -50
        );
        assert!(
            tracker
                .get_recent(10)
                .expect("history")
                .iter()
                .any(|r| r.saved_tokens == -100)
        );
    }

    #[test]
    fn test_signed_savings_positive_zero_and_empty_cases() {
        for (rows, expected, pct) in [
            (vec![], 0, 0.0),
            (vec![(100, 50), (100, 120)], 30, 15.0),
            (vec![(100, 50), (100, 150)], 0, 0.0),
            (vec![(0, 20), (0, 0)], -20, 0.0),
        ] {
            let tracker = Tracker::new_in_memory().expect("create tracker");
            for (input, output) in &rows {
                tracker
                    .record("cmd", "rtk mixed", *input, *output, 0)
                    .expect("record");
            }
            let summary = tracker.get_summary().expect("summary");
            assert_eq!(summary.total_saved, expected);
            assert_eq!(summary.avg_savings_pct, pct);
            assert_eq!(
                tracker.total_tokens_saved().expect("telemetry total"),
                expected
            );
            assert_eq!(
                tracker.overall_savings_pct().expect("telemetry percentage"),
                pct
            );
            if !rows.is_empty() {
                assert_eq!(summary.by_command[0].2, expected);
                assert_eq!(summary.by_command[0].3, pct);
                for (saved, rate) in tracker
                    .get_all_days()
                    .expect("daily")
                    .iter()
                    .map(|d| (d.saved_tokens, d.savings_pct))
                    .chain(
                        tracker
                            .get_by_week()
                            .expect("weekly")
                            .iter()
                            .map(|w| (w.saved_tokens, w.savings_pct)),
                    )
                    .chain(
                        tracker
                            .get_by_month()
                            .expect("monthly")
                            .iter()
                            .map(|m| (m.saved_tokens, m.savings_pct)),
                    )
                {
                    assert_eq!((saved, rate), (expected, pct));
                }
            }
        }
    }

    // avg_savings_per_command keeps the honest signed value: a command whose filter
    // consistently emits more than it saves yields a negative average (mirroring
    // overall_savings_pct), never saturated to a fake 0. This is the aggregate that
    // feeds the telemetry payload, so this pins that telemetry can carry a negative
    // savings signal instead of hiding a regressing filter behind 0%.
    #[test]
    fn test_avg_savings_per_command_reflects_negative() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        // 100 tokens in, 150 out: the filter made things worse => -50% per-command.
        tracker
            .record("cmd", "rtk worse", 100, 150, 5)
            .expect("Failed to record worsening command");

        // Single command group, AVG(savings_pct) == -50%: the aggregate stays negative.
        let avg = tracker
            .avg_savings_per_command()
            .expect("avg_savings_per_command");
        assert!(
            (avg - (-50.0)).abs() < 1e-9,
            "expected honest -50% aggregate, got {avg}"
        );
        // Upper bound still holds (a real saving never exceeds 100%).
        assert!(avg <= 100.0, "aggregate must never exceed 100, got {avg}");
    }

    // 5. TimedExecution::track records with exec_time > 0
    //
    // TimedExecution::track() hardcodes Tracker::new() internally (real
    // on-disk DB via get_db_path()), so it can't take an in-memory tracker
    // like the tests above. Point RTK_DB_PATH at a private temp file instead —
    // otherwise get_recent(5) races against every other test concurrently
    // inserting into the same shared default DB and can miss this test's own
    // record once 5+ other rows land first.
    #[test]
    fn test_timed_execution_records_time() {
        let db_path = test_isolation::scratch_dir().join(format!(
            "rtk_test_timed_exec_records_{}.db",
            std::process::id()
        ));
        // nosemgrep: filesystem-deletion -- test-only cleanup of this test's own throwaway temp DB file, not production/user data.
        let _ = std::fs::remove_file(&db_path);
        user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
            let timer = TimedExecution::start();
            std::thread::sleep(std::time::Duration::from_millis(10));
            timer.track("test cmd", "rtk test", "raw input data", "filtered");

            // Verify via DB that record exists
            let tracker = Tracker::new().expect("Failed to create tracker");
            let recent = tracker.get_recent(5).expect("Failed to get recent");
            assert!(recent.iter().any(|r| r.rtk_cmd == "rtk test"));
        });
        // nosemgrep: filesystem-deletion -- test-only cleanup of this test's own throwaway temp DB file, not production/user data.
        let _ = std::fs::remove_file(&db_path);
    }

    // 6. TimedExecution::track_passthrough records with 0 tokens
    // Same isolation rationale as test_timed_execution_records_time above.
    #[test]
    fn test_timed_execution_passthrough() {
        let db_path = test_isolation::scratch_dir().join(format!(
            "rtk_test_timed_exec_passthrough_{}.db",
            std::process::id()
        ));
        // nosemgrep: filesystem-deletion -- test-only cleanup of this test's own throwaway temp DB file, not production/user data.
        let _ = std::fs::remove_file(&db_path);
        user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
            let timer = TimedExecution::start();
            timer.track_passthrough("git tag", "rtk git tag");
            timer.track_passthrough(
                "git show HEAD:file.txt",
                "rtk:passthrough git show HEAD:file.txt",
            );
            timer.track_passthrough("claude", "rtk fallback: claude");

            let tracker = Tracker::new().expect("Failed to create tracker");
            let recent = tracker.get_recent(5).expect("Failed to get recent");

            for label in [
                "rtk:passthrough git tag",
                "rtk:passthrough git show HEAD:file.txt",
                "rtk fallback: claude",
            ] {
                let pt = recent
                    .iter()
                    .find(|r| r.rtk_cmd == label)
                    .unwrap_or_else(|| panic!("Passthrough record not found: {label}"));

                // savings_pct should be 0 for passthrough
                assert_eq!(pt.savings_pct, 0.0);
                assert_eq!(pt.saved_tokens, 0);
            }
        });
        // nosemgrep: filesystem-deletion -- test-only cleanup of this test's own throwaway temp DB file, not production/user data.
        let _ = std::fs::remove_file(&db_path);
    }

    // 7. get_db_path respects environment variable RTK_DB_PATH
    // 8. get_db_path falls back to default when no custom config
    // Combined into one test so the set and unset cases cannot interleave.
    #[test]
    fn test_db_path_env_and_default() {
        let custom_path = test_isolation::scratch_dir().join("rtk_test_custom.db");
        user_env::with_path("RTK_DB_PATH", Some(&custom_path), || {
            let db_path = get_db_path().expect("Failed to get db path");
            assert_eq!(db_path, custom_path);
        });

        user_env::with_vars(&[("RTK_DB_PATH", None)], || {
            // This test's scratch database, never the developer's own.
            let db_path = get_db_path().expect("Failed to get db path");
            assert_eq!(db_path, test_isolation::db_path());
        });
    }

    // 8b. Tracker::new() stamps a fresh DB at SCHEMA_VERSION, and a second open
    // on the same file still works.
    #[test]
    fn test_schema_migration_gated_by_user_version() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
            let tracker = Tracker::new().expect("first open should run migrations");
            assert_eq!(user_version(&tracker.conn.conn), SCHEMA_VERSION);
            assert_eq!(
                application_id(&tracker.conn.conn),
                DbKind::Tracking.application_id()
            );
            drop(tracker);

            // Second open on the same file must skip migrations without erroring, and
            // the DB must still be fully usable (tables from the first open persist).
            let tracker2 = Tracker::new().expect("second open should skip migrations cleanly");
            tracker2
                .record("git status", "rtk git status", 100, 20, 50)
                .expect("commands table should already exist and accept writes");
        });
    }

    // 8c. Re-running every step (what ensure_schema_fresh()/MigrationMode::Always
    // does) recreates a table dropped out-of-band, even though user_version is
    // already at SCHEMA_VERSION: the self-heal `rtk init` provides.
    #[test]
    fn test_run_schema_migrations_heals_dropped_table_when_forced() {
        const INSERT_DECISION: &str = "INSERT INTO hook_decisions (timestamp, session_id, tool_use_id, raw_cmd, decision, rtk_version) VALUES ('t','s','u','c','allow','0')";
        let conn = Connection::open_in_memory().expect("open should succeed");

        run_schema_migrations(&conn, MigrationMode::Always)
            .expect("first migration run should succeed");
        conn.execute("DROP TABLE hook_decisions", [])
            .expect("drop should succeed");
        assert!(
            conn.execute(INSERT_DECISION, []).is_err(),
            "table should genuinely be gone after DROP"
        );

        run_schema_migrations(&conn, MigrationMode::Always)
            .expect("forced re-run should recreate the dropped table");
        conn.execute(INSERT_DECISION, [])
            .expect("hook_decisions table should exist and accept writes again");
    }

    fn apply_migrations(
        conn: &Connection,
        mode: MigrationMode,
        steps: &[(SchemaVersion, Migration)],
    ) -> Result<()> {
        db::apply_migrations(conn, &Schema { steps, ..SCHEMA }, mode)
    }

    /// A database as a build whose newest schema version is `to` leaves it.
    fn seed_schema(conn: &Connection, to: SchemaVersion) {
        apply_migrations(conn, MigrationMode::Always, &MIGRATIONS[..to as usize])
            .expect("seed migrations should succeed");
    }

    /// Opens `db_path` the way every `rtk <cmd>` does, through the gated path.
    fn upgrade_through_tracker(db_path: &std::path::Path) -> Connection {
        user_env::with_path("RTK_DB_PATH", Some(db_path), || {
            Tracker::new().expect("upgrade should succeed").conn.conn
        })
    }

    #[test]
    fn test_upgrade_from_unversioned_db_applies_initial() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        Connection::open(&db_path)
            .expect("open should succeed")
            .execute_batch(
                "CREATE TABLE commands (
                    id INTEGER PRIMARY KEY,
                    timestamp TEXT NOT NULL,
                    original_cmd TEXT NOT NULL,
                    rtk_cmd TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    saved_tokens INTEGER NOT NULL,
                    savings_pct REAL NOT NULL
                );
                INSERT INTO commands (timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens, saved_tokens, savings_pct)
                VALUES ('2026-01-01T00:00:00Z', 'git log', 'rtk git log', 100, 20, 80, 80.0);",
            )
            .expect("unversioned schema should seed");

        let conn = upgrade_through_tracker(&db_path);
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        let (rows, project_path, exec_time_ms): (i64, String, i64) = conn
            .query_row(
                "SELECT COUNT(*), MAX(project_path), MAX(exec_time_ms) FROM commands",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("added columns should be readable");
        assert_eq!((rows, project_path.as_str(), exec_time_ms), (1, "", 0));
        for table in ["parse_failures", "hook_decisions"] {
            assert!(table_exists(&conn, table), "{table} should be created");
        }
    }

    /// Releases before `DbKind::Tracking.application_id()` left their files untagged.
    #[test]
    fn test_untagged_legacy_database_is_upgraded_and_tagged() {
        for stamped in [SchemaVersion::Initial, SchemaVersion::EngineTables] {
            let tmp = test_isolation::tempdir();
            let db_path = tmp.path().join("history.db");
            {
                let conn = Connection::open(&db_path).expect("open should succeed");
                seed_schema(&conn, stamped);
                conn.pragma_update(None, "application_id", 0)
                    .expect("tag should be cleared");
            }

            let conn = upgrade_through_tracker(&db_path);
            assert_eq!(user_version(&conn), SCHEMA_VERSION, "from {stamped:?}");
            assert_eq!(
                application_id(&conn),
                DbKind::Tracking.application_id(),
                "from {stamped:?}"
            );
        }
    }

    /// A backup restored as `0444` opens read-only; the chmod to `0600` has to be
    /// followed by a new connection, or every write fails for the whole process.
    /// Skipped where the file stays writable anyway (root).
    #[cfg(unix)]
    fn read_only_copy_of(db_path: &std::path::Path) -> bool {
        db::testing::chmod(db_path, 0o444);
        std::fs::OpenOptions::new()
            .write(true)
            .open(db_path)
            .is_err()
    }

    #[test]
    #[cfg(unix)]
    fn test_a_read_only_database_is_made_writable_and_written() {
        for (stamped, symlinked) in [
            (SchemaVersion::EngineTables, false),
            (SchemaVersion::InitialRecheck, false),
            (SchemaVersion::EngineTables, true),
            (SchemaVersion::InitialRecheck, true),
        ] {
            let tmp = test_isolation::tempdir();
            let db_path = tmp.path().join("history.db");
            let read_only = user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
                drop(Tracker::new().expect("a new database should open"));
                if stamped as i64 != SCHEMA_VERSION {
                    // An outdated copy: the steps above its stamp are still to run.
                    let conn = Connection::open(&db_path).expect("open should succeed");
                    conn.pragma_update(None, "user_version", stamped as i64)
                        .expect("stamp should be lowered");
                }
                read_only_copy_of(&db_path)
            });
            if !read_only {
                eprintln!(
                    "skipped (stamped {stamped:?}): a 0444 database stays writable for this user (root)"
                );
                continue;
            }

            // The sidecars of the read-only connection, which copy the file's mode,
            // are next to the file a symlink resolves to.
            let open_path = if symlinked {
                let link = tmp.path().join("link.db");
                std::os::unix::fs::symlink(&db_path, &link).expect("symlink should be created");
                link
            } else {
                db_path.clone()
            };
            user_env::with_path("RTK_DB_PATH", Some(&open_path), || {
                let tracker = Tracker::new().expect("a read-only copy should open writable");
                tracker
                    .record("git status", "rtk git status", 100, 20, 5)
                    .expect("the first write should succeed");
                assert_eq!(user_version(&tracker.conn.conn), SCHEMA_VERSION);
            });
        }
    }

    #[test]
    fn test_current_untagged_database_is_tagged_by_init_not_by_a_plain_open() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        {
            let conn = Connection::open(&db_path).expect("open should succeed");
            run_schema_migrations(&conn, MigrationMode::Always).expect("schema should be created");
            conn.pragma_update(None, "application_id", 0)
                .expect("tag should be cleared");
        }

        assert_eq!(application_id(&upgrade_through_tracker(&db_path)), 0);
        user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
            ensure_schema_fresh().expect("rtk init should succeed");
        });
        let conn = Connection::open(&db_path).expect("open should succeed");
        assert_eq!(application_id(&conn), DbKind::Tracking.application_id());
    }

    #[test]
    fn test_upgrade_from_initial_applies_later_steps() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        Connection::open(&db_path)
            .map(|conn| seed_schema(&conn, SchemaVersion::Initial))
            .expect("open should succeed");

        let conn = upgrade_through_tracker(&db_path);
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        for table in ["classifier_cache", "engine_attribution"] {
            assert!(table_exists(&conn, table), "{table} should be created");
        }
    }

    /// Creates a table without `IF NOT EXISTS`, so running this step twice on
    /// one database fails, whatever later steps do.
    fn create_replay_probe(conn: &Connection) -> Result<()> {
        conn.execute("CREATE TABLE replay_probe (x INTEGER)", [])?;
        Ok(())
    }

    #[test]
    fn test_upgrade_does_not_replay_steps_at_or_below_the_stamp() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        let steps = [
            (SchemaVersion::Initial, migrate_initial as Migration),
            (SchemaVersion::EngineTables, create_replay_probe),
            (SchemaVersion::InitialRecheck, migrate_initial),
        ];
        apply_migrations(&conn, MigrationMode::Always, &steps[..2])
            .expect("seed migrations should succeed");

        apply_migrations(&conn, MigrationMode::GatedByVersion, &steps)
            .expect("only the step above the stamp should run");
        assert_eq!(user_version(&conn), SchemaVersion::InitialRecheck as i64);
    }

    /// Releases that stamped 1 or 2 discarded the error of a refused ALTER (a
    /// busy lock, for one) and stamped the database anyway.
    #[test]
    fn test_upgrade_restores_a_column_an_old_release_failed_to_add() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        {
            let conn = Connection::open(&db_path).expect("open should succeed");
            seed_schema(&conn, SchemaVersion::EngineTables);
            conn.execute_batch(
                "DROP INDEX idx_project_path_timestamp;
                 ALTER TABLE commands DROP COLUMN project_path;",
            )
            .expect("reshape should succeed");
        }

        let conn = upgrade_through_tracker(&db_path);
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        let has_column = db::column_exists(&conn, "commands", "project_path")
            .expect("pragma_table_info should be readable");
        assert!(has_column, "commands.project_path should be restored");
        assert!(schema_object_exists(
            &conn,
            "index",
            "idx_project_path_timestamp"
        ));
    }

    fn create_later_table(conn: &Connection) -> Result<()> {
        conn.execute("CREATE TABLE later_step (x INTEGER)", [])?;
        Ok(())
    }

    /// Another process holds the lock while this one waits on it and applies
    /// every step after Initial: this one re-reads the stamp under the lock,
    /// skips those steps (replaying one would fail on the probe) and still
    /// applies the one after them (`Next` stands in for the step a later build
    /// adds).
    #[test]
    fn test_gated_migration_rereads_version_under_lock() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        let writer = Connection::open(&db_path).expect("open should succeed");
        enable_wal(&writer);
        seed_schema(&writer, SchemaVersion::Initial);
        writer
            .execute_batch("BEGIN IMMEDIATE")
            .expect("lock should succeed");
        create_replay_probe(&writer).expect("probe should be created");
        writer
            .pragma_update(None, "user_version", SCHEMA_VERSION)
            .expect("stamp should succeed");

        let migrator = spawn_waiter(&db_path, |conn| {
            // Every step after Initial creates the probe, so replaying any of
            // them fails.
            let mut steps = vec![MIGRATIONS[0]];
            steps.extend(
                MIGRATIONS[1..]
                    .iter()
                    .map(|&(version, _)| (version, create_replay_probe as Migration)),
            );
            steps.push((SchemaVersion::Next, create_later_table));
            apply_migrations(conn, MigrationMode::GatedByVersion, &steps)
        });
        migrator.wait_until_blocked();
        writer
            .execute_batch("COMMIT")
            .expect("commit should succeed");
        migrator.join().expect("gated migration should succeed");

        assert!(
            table_exists(&writer, "later_step"),
            "the steps after a skipped one should still run"
        );
        assert_eq!(user_version(&writer), SchemaVersion::Next as i64);
    }

    #[test]
    fn test_init_failing_on_a_newer_database_keeps_its_stamp() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        run_schema_migrations(&conn, MigrationMode::Always).expect("schema should be created");
        let newer = SCHEMA_VERSION + 1;
        conn.pragma_update(None, "user_version", newer)
            .expect("stamp should succeed");

        apply_migrations(
            &conn,
            MigrationMode::Always,
            &[
                (SchemaVersion::Initial, migrate_initial),
                (SchemaVersion::EngineTables, failing_step),
            ],
        )
        .expect_err("the failing step should fail the run");
        assert_eq!(
            user_version(&conn),
            newer,
            "only a completed run hands the database back"
        );
    }

    #[test]
    fn test_init_failing_on_an_outdated_database_keeps_the_steps_it_completed() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        seed_schema(&conn, SchemaVersion::Initial);

        apply_migrations(
            &conn,
            MigrationMode::Always,
            &[
                (SchemaVersion::Initial, migrate_initial),
                (SchemaVersion::EngineTables, migrate_engine_tables),
                (SchemaVersion::InitialRecheck, failing_step),
            ],
        )
        .expect_err("the failing step should fail the run");
        assert_eq!(
            user_version(&conn),
            SchemaVersion::EngineTables as i64,
            "the step that completed is stamped"
        );
    }

    #[test]
    fn test_current_database_opens_without_the_lock() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        let writer = Connection::open(&db_path).expect("open should succeed");
        enable_wal(&writer);
        run_schema_migrations(&writer, MigrationMode::Always).expect("schema should be created");
        writer
            .execute_batch("BEGIN IMMEDIATE")
            .expect("lock should succeed");

        let conn = Connection::open(&db_path).expect("open should succeed");
        conn.busy_timeout(std::time::Duration::ZERO)
            .expect("busy timeout should be set");
        run_schema_migrations(&conn, MigrationMode::GatedByVersion)
            .expect("a current database should need no lock");

        writer
            .execute_batch("ROLLBACK")
            .expect("rollback should succeed");
    }

    #[test]
    fn test_newer_stamp_kept_by_tracker_and_lowered_by_init() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        let newer = SCHEMA_VERSION + 1;
        {
            let conn = Connection::open(&db_path).expect("open should succeed");
            run_schema_migrations(&conn, MigrationMode::Always).expect("schema should be created");
            conn.pragma_update(None, "user_version", newer)
                .expect("stamp should succeed");
            conn.execute("DROP TABLE hook_decisions", [])
                .expect("drop should succeed");
        }

        assert_eq!(user_version(&upgrade_through_tracker(&db_path)), newer);

        user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
            ensure_schema_fresh().expect("rtk init should succeed");
        });
        let conn = Connection::open(&db_path).expect("open should succeed");
        assert_eq!(
            user_version(&conn),
            SCHEMA_VERSION,
            "rtk init should hand the database back at its own version"
        );
        assert!(
            table_exists(&conn, "hook_decisions"),
            "rtk init should re-apply every step it knows"
        );
    }

    #[test]
    fn test_init_brings_an_outdated_database_to_current() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        seed_schema(&conn, SchemaVersion::Initial);

        run_schema_migrations(&conn, MigrationMode::Always).expect("rtk init's run should succeed");
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        assert!(table_exists(&conn, "engine_attribution"));
    }

    #[test]
    fn test_upgrade_backfills_null_project_paths() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        conn.execute_batch(
            "CREATE TABLE commands (
                id INTEGER PRIMARY KEY,
                timestamp TEXT NOT NULL,
                original_cmd TEXT NOT NULL,
                rtk_cmd TEXT NOT NULL,
                input_tokens INTEGER NOT NULL,
                output_tokens INTEGER NOT NULL,
                saved_tokens INTEGER NOT NULL,
                savings_pct REAL NOT NULL,
                project_path TEXT
            );
            INSERT INTO commands (timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens, saved_tokens, savings_pct)
            VALUES ('2026-01-01T00:00:00Z', 'git log', 'rtk git log', 100, 20, 80, 80.0);",
        )
        .expect("schema without a project_path default should seed");

        run_schema_migrations(&conn, MigrationMode::GatedByVersion)
            .expect("upgrade should succeed");
        let nulls: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM commands WHERE project_path IS NULL",
                [],
                |row| row.get(0),
            )
            .expect("commands should be readable");
        assert_eq!(nulls, 0);
    }

    #[test]
    fn test_initial_alter_backfill_and_index_errors_fail_the_step() {
        // Each setup makes one Initial statement fail: the two ALTERs and the
        // project index are the only ones with something to write, and
        // `query_only` refuses the backfill UPDATE even when no row matches.
        let cases = [
            (
                "ALTER TABLE commands DROP COLUMN exec_time_ms; PRAGMA query_only = ON;",
                "add column commands.exec_time_ms",
            ),
            (
                "DROP INDEX idx_project_path_timestamp;
                 ALTER TABLE commands DROP COLUMN project_path;
                 PRAGMA query_only = ON;",
                "add column commands.project_path",
            ),
            ("PRAGMA query_only = ON;", "backfill commands.project_path"),
            (
                "DROP INDEX idx_project_path_timestamp;
                 CREATE TABLE idx_project_path_timestamp (x INTEGER);",
                "index commands by project",
            ),
        ];
        for (setup, statement) in cases {
            let conn = Connection::open_in_memory().expect("open should succeed");
            seed_schema(&conn, SchemaVersion::Initial);
            conn.execute_batch(setup).expect("setup should succeed");

            let err =
                migrate_initial(&conn).expect_err("the failing statement should fail the step");
            assert!(
                format!("{err:#}").contains(statement),
                "error should name `{statement}`: {err:#}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_failed_migration_still_restricts_db_files() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        // Held open so the sidecars outlive it; the view fails the Initial step.
        let holder = Connection::open(&db_path).expect("open should succeed");
        enable_wal(&holder);
        holder
            .execute("CREATE VIEW commands AS SELECT 1 AS id", [])
            .expect("view should be created");
        let sidecars = db::db_sidecars(&db_path);
        for sidecar in &sidecars {
            db::testing::chmod(sidecar, 0o644);
        }

        user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
            let tracker = Tracker::new().expect("the failing step should not fail the open");
            assert!(tracker.not_upgraded().is_some(), "the Initial step failed");
        });
        for sidecar in &sidecars {
            assert_eq!(
                db::testing::mode_bits(sidecar),
                0o600,
                "expected 0600 on {}",
                sidecar.display()
            );
        }
    }

    #[test]
    fn test_failed_migration_step_keeps_previous_version() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        // An index holding the name makes the EngineTables step's CREATE TABLE fail.
        conn.execute_batch(
            "CREATE TABLE blocker (x INTEGER);
             CREATE INDEX engine_attribution ON blocker(x);",
        )
        .expect("blocking index should be created");

        let err = run_schema_migrations(&conn, MigrationMode::GatedByVersion)
            .expect_err("EngineTables step should fail");
        assert!(
            format!("{err:#}").contains("EngineTables"),
            "error should name the failed step: {err:#}"
        );
        assert_eq!(
            user_version(&conn),
            SchemaVersion::Initial as i64,
            "the Initial step should stay committed and stamped"
        );
        assert!(table_exists(&conn, "hook_decisions"));
        assert!(
            !table_exists(&conn, "classifier_cache"),
            "the failed step's earlier statements should be rolled back"
        );

        conn.execute("DROP INDEX engine_attribution", [])
            .expect("drop should succeed");
        run_schema_migrations(&conn, MigrationMode::GatedByVersion).expect("retry should succeed");
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        assert!(table_exists(&conn, "classifier_cache"));
    }

    // 9. project_filter_params uses GLOB pattern with * wildcard // added
    #[test]
    fn test_project_filter_params_glob_pattern() {
        let (exact, glob) = project_filter_params(Some("/home/user/project"));
        assert_eq!(exact.unwrap(), "/home/user/project");
        // Must use * (GLOB) not % (LIKE) for subdirectory prefix matching
        let glob_val = glob.unwrap();
        assert!(glob_val.ends_with('*'), "GLOB pattern must end with *");
        assert!(!glob_val.contains('%'), "Must not contain LIKE wildcard %");
        assert_eq!(
            glob_val,
            format!("/home/user/project{}*", std::path::MAIN_SEPARATOR)
        );
    }

    // 10. project_filter_params returns None for None input // added
    #[test]
    fn test_project_filter_params_none() {
        let (exact, glob) = project_filter_params(None);
        assert!(exact.is_none());
        assert!(glob.is_none());
    }

    // 11. GLOB pattern safe with underscores in path names // added
    #[test]
    fn test_project_filter_params_underscore_safe() {
        // In LIKE, _ matches any single char; in GLOB, _ is literal
        let (exact, glob) = project_filter_params(Some("/home/user/my_project"));
        assert_eq!(exact.unwrap(), "/home/user/my_project");
        let glob_val = glob.unwrap();
        // _ must be preserved literally (GLOB treats _ as literal, LIKE does not)
        assert!(glob_val.contains("my_project"));
        assert_eq!(
            glob_val,
            format!("/home/user/my_project{}*", std::path::MAIN_SEPARATOR)
        );
    }

    // 12. record_parse_failure + get_parse_failure_summary roundtrip
    #[test]
    fn test_parse_failure_roundtrip() {
        // In-memory: isolated per-test DB, see test_tracker_record_and_recent.
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        let test_cmd = "git -C /path status test";

        tracker
            .record_parse_failure(test_cmd, "unrecognized subcommand", true)
            .expect("Failed to record parse failure");

        let summary = tracker
            .get_parse_failure_summary_filtered(None)
            .expect("Failed to get summary");

        assert!(summary.total >= 1);
        assert!(summary.recent.iter().any(|r| r.raw_command == test_cmd));
    }

    // 13. recovery_rate calculation
    #[test]
    fn test_parse_failure_recovery_rate() {
        // In-memory: isolated per-test DB, see test_tracker_record_and_recent.
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");

        // 2 successes, 1 failure
        tracker
            .record_parse_failure("cmd_ok1", "err", true)
            .unwrap();
        tracker
            .record_parse_failure("cmd_ok2", "err", true)
            .unwrap();
        tracker
            .record_parse_failure("cmd_fail", "err", false)
            .unwrap();

        let summary = tracker.get_parse_failure_summary_filtered(None).unwrap();
        // Isolated DB, so the rate is now exact: 2/3 successes ≈ 66.7%.
        assert!((summary.recovery_rate - 66.7).abs() < 0.1);
    }

    /// Backdated tracker: one row per retained history table 10 days old,
    /// with an explicit retention window.
    #[cfg(test)]
    fn tracker_with_10_day_old_rows(history_days: i64) -> Tracker {
        tracker_with_rows_aged(history_days, 10)
    }

    /// Backdated tracker: one row per retained history table `age_days` old,
    /// with an explicit retention window.
    fn tracker_with_rows_aged(history_days: i64, age_days: i64) -> Tracker {
        let mut t = Tracker::new_in_memory().expect("in-memory tracker");
        t.history_days = history_days;
        let old = Utc::now() - chrono::Duration::days(age_days);
        let old_day = old.format("%Y-%m-%d").to_string();
        let old = old.to_rfc3339();
        t.conn
            .execute(
                "INSERT INTO commands
                 (timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                  saved_tokens, savings_pct, exec_time_ms, project_path)
                 VALUES (?1, 'old cmd', 'rtk old cmd', 100, 20, 80, 80.0, 0, '')",
                params![old],
            )
            .expect("insert backdated command");
        t.conn
            .execute(
                "INSERT INTO parse_failures
                 (timestamp, raw_command, error_message, fallback_succeeded)
                 VALUES (?1, 'old raw', 'old err', 1)",
                params![old],
            )
            .expect("insert backdated parse failure");
        t.conn
            .execute(
                "INSERT INTO hook_decisions
                 (timestamp, session_id, tool_use_id, raw_cmd, decision, rtk_version)
                 VALUES (?1, 'old session', 'old tool', 'old raw', 'allow', '0.51.0')",
                params![old],
            )
            .expect("insert backdated hook decision");
        t.conn
            .execute(
                "INSERT INTO engine_attribution
                 (day, site, kind, name, calls, tokens_in, tokens_out)
                 VALUES (?1, 'old site', 'pipeline', 'old pipeline', 1, 100, 20)",
                params![old_day],
            )
            .expect("insert backdated engine attribution");
        t
    }

    #[test]
    fn test_recall_cleanup_respects_configured_retention() {
        for (history_days, expected) in [(3, 0), (30, 1)] {
            let t = tracker_with_10_day_old_rows(history_days);
            let old = (Utc::now() - chrono::Duration::days(10)).to_rfc3339();
            t.conn.execute(
                "INSERT INTO recall_events (event_id, timestamp, emitted_bytes, output_tokens) VALUES ('old', ?1, 4, 1)",
                params![old],
            ).expect("insert backdated recall event");
            t.record_recall_event(4, None, None)
                .expect("recording the fresh event should also prune old ones");
            assert_eq!(
                t.output_accounting(None)
                    .expect("accounting")
                    .retention_days,
                history_days
            );
            let old_count: i64 = t
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM recall_events WHERE event_id = 'old'",
                    [],
                    |r| r.get(0),
                )
                .expect("count old recall events");
            let fresh_count: i64 = t
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM recall_events WHERE event_id != 'old' AND invoking_id IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .expect("count fresh recall events");
            assert_eq!(old_count, expected);
            assert_eq!(fresh_count, 1);
        }
    }

    // Regression: cleanup_old hardcoded DEFAULT_HISTORY_DAYS, so tracking.history_days
    // was declared, defaulted, written into config.toml, documented — and never read.
    // Both directions are asserted deliberately: a hardcoded 90 still passes the
    // "retained" half, so only the "pruned" half catches the regression, and only the
    // pair proves the field is what drives the cutoff.
    #[test]
    fn test_cleanup_old_prunes_beyond_configured_history_days() {
        let t = tracker_with_10_day_old_rows(3);

        t.record("git status", "rtk git status fresh", 100, 20, 5)
            .expect("record triggers cleanup_old");

        let stale: i64 = t
            .conn
            .query_row(
                "SELECT COUNT(*) FROM commands WHERE rtk_cmd = 'rtk old cmd'",
                [],
                |r| r.get(0),
            )
            .expect("count commands");
        assert_eq!(
            stale, 0,
            "10-day-old command should be pruned at 3-day retention"
        );

        let stale_pf: i64 = t
            .conn
            .query_row(
                "SELECT COUNT(*) FROM parse_failures WHERE raw_command = 'old raw'",
                [],
                |r| r.get(0),
            )
            .expect("count parse_failures");
        assert_eq!(
            stale_pf, 0,
            "10-day-old parse failure should be pruned at 3-day retention"
        );
        assert!(
            t.hook_decisions_since(DateTime::<Utc>::MIN_UTC)
                .expect("query hook decisions")
                .is_empty(),
            "10-day-old hook decision should be pruned at 3-day retention"
        );
        assert!(
            t.attribution("pipeline", 30)
                .expect("query engine attribution")
                .is_empty(),
            "10-day-old engine attribution should be pruned at 3-day retention"
        );
    }

    #[test]
    fn test_cleanup_old_retains_within_configured_history_days() {
        let t = tracker_with_10_day_old_rows(30);

        t.record("git status", "rtk git status fresh", 100, 20, 5)
            .expect("record triggers cleanup_old");

        let stale: i64 = t
            .conn
            .query_row(
                "SELECT COUNT(*) FROM commands WHERE rtk_cmd = 'rtk old cmd'",
                [],
                |r| r.get(0),
            )
            .expect("count commands");
        assert_eq!(
            stale, 1,
            "10-day-old command should survive 30-day retention"
        );
        assert_eq!(
            t.hook_decisions_since(DateTime::<Utc>::MIN_UTC)
                .expect("query hook decisions")
                .len(),
            1,
            "10-day-old hook decision should survive 30-day retention"
        );
        assert_eq!(
            t.attribution("pipeline", 30)
                .expect("query engine attribution")
                .len(),
            1,
            "10-day-old engine attribution should survive 30-day retention"
        );
    }

    #[test]
    fn test_cleanup_hook_decisions_uses_configured_history_days() {
        for (history_days, expected) in [(3, 0), (30, 1)] {
            let t = tracker_with_10_day_old_rows(history_days);
            t.cleanup_hook_decisions().expect("cleanup hook decisions");
            assert_eq!(
                t.hook_decisions_since(DateTime::<Utc>::MIN_UTC)
                    .expect("query hook decisions")
                    .len(),
                expected,
                "10-day-old hook decision at {history_days}-day retention"
            );
        }
    }

    // The rows are older than DEFAULT_HISTORY_DAYS, so falling back to the default
    // window would prune them: an unrepresentable cutoff keeps everything.
    #[test]
    fn test_cleanup_old_retains_with_unrepresentable_cutoff() {
        for history_days in [99_999_999, i64::from(u32::MAX)] {
            let t = tracker_with_rows_aged(history_days, 400);
            t.record("git status", "rtk git status fresh", 100, 20, 5)
                .expect("record with an unrepresentable cutoff");

            for (table, expected) in [
                ("commands", 2),
                ("parse_failures", 1),
                ("hook_decisions", 1),
                ("engine_attribution", 1),
            ] {
                let count: i64 = t
                    .conn
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                    .expect("count retained rows");
                assert_eq!(count, expected, "{table} at {history_days}-day retention");
            }
        }
    }

    #[test]
    fn test_cleanup_hook_decisions_retains_with_unrepresentable_cutoff() {
        for history_days in [99_999_999, i64::from(u32::MAX)] {
            let t = tracker_with_rows_aged(history_days, 400);
            t.cleanup_hook_decisions()
                .expect("hook cleanup with an unrepresentable cutoff");
            assert_eq!(
                t.hook_decisions_since(DateTime::<Utc>::MIN_UTC)
                    .expect("query hook decisions")
                    .len(),
                1,
                "400-day-old hook decision at {history_days}-day retention"
            );
        }
    }

    #[test]
    fn test_tracker_new_reads_configured_history_days() {
        let root = test_isolation::tempdir();
        test_isolation::with_root(root.path(), || {
            let config_dir = user_dirs::config().expect("isolated config directory");
            std::fs::create_dir_all(&config_dir).expect("create config directory");
            std::fs::write(
                config_dir.join("config.toml"),
                "[tracking]\nenabled = true\nhistory_days = 7\n",
            )
            .expect("write tracking config");

            let db_path = root.path().join("configured-history.db");
            user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
                let t = Tracker::new().expect("tracker from config");
                assert_eq!(t.history_days, 7);
                assert_eq!(
                    t.output_accounting(None)
                        .expect("configured accounting")
                        .retention_days,
                    7
                );
            });
        });
    }

    #[test]
    fn test_resolve_history_days() {
        assert_eq!(
            resolve_history_days(Some(30)),
            30,
            "honors a configured value"
        );
        // A missing/unparseable config (including a [tracking] section that omits
        // history_days, which fails the whole parse) must not change retention.
        assert_eq!(
            resolve_history_days(None),
            DEFAULT_HISTORY_DAYS,
            "absent config falls back to the default"
        );
        // A typo'd 0 would otherwise delete the entire history on the next write.
        assert_eq!(
            resolve_history_days(Some(0)),
            DEFAULT_HISTORY_DAYS,
            "zero falls back rather than wiping history"
        );
    }

    // 14. record_parse_failure stamps the current working directory
    #[test]
    fn test_parse_failure_records_project_path() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");

        tracker
            .record_parse_failure("git -C /path status", "unrecognized subcommand", false)
            .expect("Failed to record parse failure");

        let stored: String = tracker
            .conn
            .query_row("SELECT project_path FROM parse_failures", [], |row| {
                row.get(0)
            })
            .expect("Failed to read project_path");

        assert_eq!(
            stored,
            current_project_path_string(),
            "parse failure should be stamped with the cwd, like commands are"
        );
        assert!(
            !stored.is_empty(),
            "cwd is resolvable in the test harness, so project_path must not be empty"
        );
    }

    // 15. Project filter scopes failures to a project and its subdirectories
    #[test]
    fn test_parse_failure_summary_filtered_by_project() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");
        let sep = std::path::MAIN_SEPARATOR;
        let root = format!("{sep}work{sep}alpha");
        let sub = format!("{root}{sep}crates{sep}inner");
        let other = format!("{sep}work{sep}beta");

        // Insert directly: record_parse_failure always uses the real cwd.
        for (cmd, path, ok) in [
            ("cmd_root", root.as_str(), 1),
            ("cmd_sub", sub.as_str(), 0),
            ("cmd_other", other.as_str(), 0),
        ] {
            tracker
                .conn
                .execute(
                    "INSERT INTO parse_failures (timestamp, raw_command, error_message, fallback_succeeded, project_path)
                     VALUES (?1, ?2, 'err', ?3, ?4)",
                    params![Utc::now().to_rfc3339(), cmd, ok, path],
                )
                .expect("Failed to insert parse failure");
        }

        let scoped = tracker
            .get_parse_failure_summary_filtered(Some(&root))
            .expect("Failed to get scoped summary");
        assert_eq!(
            scoped.total, 2,
            "exact match plus subdirectory, excluding the sibling project"
        );
        assert_eq!(
            scoped.recovery_rate, 50.0,
            "1 of the 2 scoped rows recovered"
        );
        assert!(
            !scoped.recent.iter().any(|r| r.raw_command == "cmd_other"),
            "a sibling project must not leak into a scoped view"
        );
        assert!(
            scoped.recent.iter().all(|r| !r.project_path.is_empty()),
            "project_path should round-trip onto the record"
        );

        let global = tracker
            .get_parse_failure_summary_filtered(None)
            .expect("Failed to get global summary");
        assert_eq!(global.total, 3, "unscoped view sees every project");
    }

    // 15b. Every scoped query filters by project: recovered rows and a repeated command
    // in a sibling project must change neither the scoped recovery rate nor top_commands.
    #[test]
    fn test_parse_failure_scoped_queries_ignore_sibling_project() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");
        let sep = std::path::MAIN_SEPARATOR;
        let alpha = format!("{sep}work{sep}alpha");
        let beta = format!("{sep}work{sep}beta");
        for (path, cmd, ok) in [
            (&alpha, "cmd_alpha", true),
            (&alpha, "cmd_alpha_bad", false),
            (&beta, "cmd_other", true),
            (&beta, "cmd_other", true),
        ] {
            tracker
                .record_parse_failure_in(path, cmd, "err", ok)
                .expect("record should succeed");
        }

        let scoped = tracker
            .get_parse_failure_summary_filtered(Some(&alpha))
            .expect("scoped summary");
        assert_eq!(scoped.total, 2);
        assert_eq!(
            scoped.recovery_rate, 50.0,
            "sibling's recovered rows must not count"
        );
        assert!(
            scoped.top_commands.iter().all(|(c, _)| c != "cmd_other"),
            "sibling's repeated command must not appear in top_commands"
        );
        assert_eq!(scoped.top_commands.len(), 2);

        let global = tracker
            .get_parse_failure_summary_filtered(None)
            .expect("global summary");
        assert_eq!(global.total, 4);
        assert_eq!(global.top_commands[0], ("cmd_other".to_string(), 2));
    }

    // 16. A database stamped at the previous version gains parse_failures.project_path
    // on the first gated open, and its existing rows read ''.
    #[test]
    fn test_upgrade_from_recall_accounting_adds_parse_failures_project_path() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        {
            let conn = Connection::open(&db_path).expect("open should succeed");
            seed_schema(&conn, SchemaVersion::RecallAccounting);
            conn.execute(
                "INSERT INTO parse_failures (timestamp, raw_command, error_message)
                 VALUES ('2026-01-01T00:00:00Z', 'legacy cmd', 'err')",
                [],
            )
            .expect("legacy row should insert");
            let has_column: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('parse_failures') WHERE name = 'project_path')",
                    [],
                    |row| row.get(0),
                )
                .expect("pragma_table_info should be readable");
            assert!(!has_column, "the seeded database predates the column");
        }

        let conn = upgrade_through_tracker(&db_path);
        assert_eq!(
            user_version(&conn),
            SchemaVersion::ParseFailuresProject as i64
        );
        let legacy: String = conn
            .query_row(
                "SELECT project_path FROM parse_failures WHERE raw_command = 'legacy cmd'",
                [],
                |row| row.get(0),
            )
            .expect("project_path column missing after the upgrade");
        assert_eq!(
            legacy, "",
            "pre-migration rows backfill to the empty string"
        );
        let index_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'idx_pf_project_path_timestamp')",
                [],
                |row| row.get(0),
            )
            .expect("sqlite_master should be readable");
        assert!(index_exists, "the project index must be created too");
    }

    // 16b. A fresh database has the column, and replaying every step (`rtk init`)
    // leaves the data alone.
    #[test]
    fn test_fresh_database_has_parse_failures_project_path_and_replay_is_idempotent() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");
        tracker
            .record_parse_failure("cmd", "err", true)
            .expect("record should succeed");
        run_schema_migrations(&tracker.conn.conn, MigrationMode::Always)
            .expect("replaying every step must succeed");
        let count: i64 = tracker
            .conn
            .query_row(
                "SELECT COUNT(*) FROM parse_failures WHERE project_path != ''",
                [],
                |row| row.get(0),
            )
            .expect("project_path should be readable");
        assert_eq!(count, 1, "replay must not disturb stamped rows");
    }

    #[test]
    fn test_reset_all_clears_both_tables() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");
        let pid = std::process::id();

        // Insert into commands
        tracker
            .record(
                "git status",
                &format!("rtk git status reset_test_{}", pid),
                100,
                20,
                50,
            )
            .expect("Failed to record command");

        // Insert into parse_failures
        tracker
            .record_parse_failure(&format!("bad_cmd_reset_test_{}", pid), "parse error", false)
            .expect("Failed to record parse failure");

        // Reset everything
        tracker.reset_all().expect("Failed to reset");

        // Both tables should be empty
        let summary = tracker.get_summary().expect("Failed to get summary");
        assert_eq!(
            summary.total_commands, 0,
            "commands table should be empty after reset"
        );

        let failures = tracker
            .get_parse_failure_summary_filtered(None)
            .expect("Failed to get failure summary");
        assert_eq!(
            failures.total, 0,
            "parse_failures table should be empty after reset"
        );
    }

    // rtk-ai/rtk#3148: ground-truth hook-decision logging, so `discover` can join
    // real hook outcomes back to transcript entries by `tool_use_id` instead of
    // re-deriving a guess from today's hook/config state.
    #[test]
    fn test_record_and_lookup_hook_decision_by_tool_use_id() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");

        tracker
            .record_hook_decision(
                "session-1",
                "toolu_abc123",
                "/home/user/project",
                "git status",
                HookOutcome::Allow,
                Some("rtk git status"),
                "0.42.4",
            )
            .expect("Failed to record hook decision");

        let cutoff = Utc::now() - chrono::Duration::days(1);
        let log = tracker
            .hook_decisions_since(cutoff)
            .expect("Failed to query hook decisions");

        let record = log
            .get("toolu_abc123")
            .expect("record not found by tool_use_id");
        assert_eq!(record.decision, HookOutcome::Allow);

        // The other columns aren't exposed on HookDecisionRecord (nothing in Rust
        // reads them back yet), but they must still be persisted correctly for
        // direct DB inspection.
        let (raw_cmd, rewritten_cmd, rtk_version): (String, Option<String>, String) = tracker
            .conn
            .query_row(
                "SELECT raw_cmd, rewritten_cmd, rtk_version FROM hook_decisions WHERE tool_use_id = ?1",
                params!["toolu_abc123"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("row not found");
        assert_eq!(raw_cmd, "git status");
        assert_eq!(rewritten_cmd.as_deref(), Some("rtk git status"));
        assert_eq!(rtk_version, "0.42.4");
    }

    #[test]
    fn test_hook_decisions_since_excludes_older_rows() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");

        tracker
            .record_hook_decision(
                "session-1",
                "toolu_old",
                "",
                "git status",
                HookOutcome::Deny,
                None,
                "0.42.4",
            )
            .expect("Failed to record hook decision");

        // Cutoff in the future — the row above should not appear.
        let cutoff = Utc::now() + chrono::Duration::days(1);
        let log = tracker
            .hook_decisions_since(cutoff)
            .expect("Failed to query hook decisions");

        assert!(!log.contains_key("toolu_old"));
    }

    #[test]
    fn test_earliest_hook_decision_timestamp() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");

        assert!(
            tracker
                .earliest_hook_decision_timestamp()
                .expect("query failed")
                .is_none()
        );

        tracker
            .record_hook_decision(
                "s",
                "toolu_1",
                "",
                "ls",
                HookOutcome::Allow,
                Some("rtk ls"),
                "0.42.4",
            )
            .expect("Failed to record hook decision");

        assert!(
            tracker
                .earliest_hook_decision_timestamp()
                .expect("query failed")
                .is_some()
        );
    }

    #[test]
    fn test_reset_all_clears_hook_decisions() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");

        tracker
            .record_hook_decision(
                "s",
                "toolu_1",
                "",
                "ls",
                HookOutcome::Allow,
                Some("rtk ls"),
                "0.42.4",
            )
            .expect("Failed to record hook decision");

        tracker.reset_all().expect("Failed to reset");

        assert!(
            tracker
                .earliest_hook_decision_timestamp()
                .expect("query failed")
                .is_none()
        );
    }

    // rtk-ai/rtk#3206 review: hook_decisions grows unbounded for a user whose
    // commands are mostly Deny/Defer'd, since record_hook_decision deliberately
    // skips the full cleanup_old() sweep and those decisions rarely trigger
    // record()/record_parse_failure()'s own cleanup. maybe_cleanup_hook_decisions
    // is a sampled backstop against that.

    #[test]
    fn test_should_sample_cleanup_pure() {
        // Deterministic for a given key (same tool_use_id always samples the same
        // way), and observably not "always true"/"always false" across a spread of
        // distinct keys — the actual hit rate isn't asserted (that would pin the
        // hash implementation), just that it's a real subset.
        let sampled: Vec<bool> = (0..2000)
            .map(|i| should_sample_cleanup(&format!("toolu_{i}"), 500))
            .collect();
        assert!(sampled.iter().any(|&s| s), "some keys should sample");
        assert!(sampled.iter().any(|&s| !s), "most keys should not sample");

        // Same key, same rate → same decision every time.
        let a = should_sample_cleanup("toolu_stable", 500);
        let b = should_sample_cleanup("toolu_stable", 500);
        assert_eq!(a, b);
    }

    #[test]
    fn test_cleanup_hook_decisions_deletes_only_stale_rows() {
        let tracker = Tracker::new_in_memory().expect("Failed to create in-memory tracker");

        // Recent row, via the real API.
        tracker
            .record_hook_decision(
                "s",
                "toolu_recent",
                "",
                "ls",
                HookOutcome::Allow,
                Some("rtk ls"),
                "0.42.4",
            )
            .expect("Failed to record hook decision");

        // Stale row, inserted directly: record_hook_decision always stamps
        // Utc::now(), so there's no other way to get an old row into the table.
        let stale_ts = (Utc::now() - chrono::Duration::days(DEFAULT_HISTORY_DAYS + 1)).to_rfc3339();
        tracker
            .conn
            .execute(
                "INSERT INTO hook_decisions (timestamp, session_id, tool_use_id, project_path, raw_cmd, decision, rewritten_cmd, rtk_version)
                 VALUES (?1, 's', 'toolu_stale', '', 'ls', 'allow', 'rtk ls', '0.42.4')",
                params![stale_ts],
            )
            .expect("Failed to insert stale row");

        // Call the sweep directly, bypassing maybe_cleanup_hook_decisions' sampling
        // gate — this test isn't exercising the sampling decision, just the DELETE.
        tracker
            .cleanup_hook_decisions()
            .expect("cleanup should succeed");

        let far_past = DateTime::<Utc>::MIN_UTC;
        let all = tracker
            .hook_decisions_since(far_past)
            .expect("query failed");
        assert!(
            all.contains_key("toolu_recent"),
            "recent row should survive cleanup"
        );
        assert!(
            !all.contains_key("toolu_stale"),
            "stale row should be deleted by cleanup"
        );
    }

    #[test]
    fn test_categorize_bun_and_deno_as_js() {
        for cmd in ["rtk bun install", "rtk bunx cowsay", "rtk deno test"] {
            assert_eq!(categorize_command(cmd), "js", "{cmd}");
        }
    }

    #[test]
    fn test_categorize_uv_as_python() {
        for cmd in ["rtk uv sync", "rtk uv run pytest", "rtk uv pip install foo"] {
            assert_eq!(categorize_command(cmd), "python", "{cmd}");
        }
    }

    // 14. get_by_command uses weighted savings rate, not unweighted average
    //
    // Regression test for: AVG(savings_pct) gave wrong results when small invocations
    // with 0% savings diluted the average of high-volume commands.
    //
    // Setup: one small command (10% savings) + one large command (95% savings).
    // Unweighted avg would be ~52.5%. Weighted rate must be ~95%.
    //
    // Rows carry a project path so the project-filtered form of the query is the one
    // under test.
    #[test]
    fn test_get_by_command_weighted_savings_rate() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        let cmd_name = "weighted_test";
        let project = "/tmp/rtk_weighted_test";

        // Override project_path by inserting directly via conn
        let saved_small = 10_i64; // 100 in - 90 out = 10 saved → 10%
        let saved_large = 95_000_i64; // 100_000 in - 5_000 out = 95_000 saved → 95%
        tracker
            .conn
            .execute(
                "INSERT INTO commands (timestamp, original_cmd, rtk_cmd, project_path, input_tokens, output_tokens, saved_tokens, savings_pct, exec_time_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    chrono::Utc::now().to_rfc3339(),
                    cmd_name, cmd_name, project,
                    100_i64, 90_i64, saved_small, 10.0_f64, 5_i64
                ],
            )
            .expect("Failed to insert small invocation");
        tracker
            .conn
            .execute(
                "INSERT INTO commands (timestamp, original_cmd, rtk_cmd, project_path, input_tokens, output_tokens, saved_tokens, savings_pct, exec_time_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    chrono::Utc::now().to_rfc3339(),
                    cmd_name, cmd_name, project,
                    100_000_i64, 5_000_i64, saved_large, 95.0_f64, 10_i64
                ],
            )
            .expect("Failed to insert large invocation");

        let by_cmd = tracker
            .get_by_command(Some(project), &CommandQuery::default())
            .expect("Failed to get by_command stats");

        let entry = by_cmd
            .iter()
            .find(|(name, _, _, _, _)| name == cmd_name)
            .expect("Test command not found in by_command stats");

        let (_name, _count, _saved, rate, _time) = entry;

        // Weighted rate = (10 + 95_000) / (100 + 100_000) * 100.0 ≈ 94.9%
        // Unweighted avg would be (10.0 + 95.0) / 2 = 52.5%
        // The gap proves the fix works.
        assert!(
            *rate > 90.0,
            "Expected weighted rate >90%, got {:.1}% — unweighted avg would be ~52.5%",
            rate
        );
    }

    // 15. The weighted rate tracks SUM(saved_tokens), not the mean of per-call percentages
    //
    // A long-tailed pair under one rtk_cmd: a 1M-token call saving 90% and a 100-token
    // call saving 10%. The mean of the two percentages is 50%; the weighted rate is
    // ~89.99% and is the figure consistent with the Saved column in the same row.
    #[test]
    fn test_weighted_rate_via_get_by_command() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");

        tracker
            .record("grep huge", "rtk grep", 1_000_000, 100_000, 50)
            .expect("record huge");
        tracker
            .record("grep tiny", "rtk grep", 100, 90, 5)
            .expect("record tiny");

        let by_command = tracker
            .get_by_command(None, &CommandQuery::default())
            .expect("get_by_command");

        let (_cmd, count, saved, pct, _avg_time) = by_command
            .iter()
            .find(|(cmd, ..)| cmd == "rtk grep")
            .expect("rtk grep row not found");

        assert_eq!(*count, 2);
        assert_eq!(*saved, 900_010);
        let expected = 900_010.0 / 1_000_100.0 * 100.0;
        assert!(
            (pct - expected).abs() < 0.01,
            "expected weighted rate ~{expected:.2}, got {pct:.2}"
        );
        assert!(
            (pct - 50.0).abs() > 1.0,
            "mean-of-percentages regression: got {pct:.2}"
        );
    }

    // 16. The rate reaches the gain summary through get_summary(), not only get_by_command
    #[test]
    fn test_weighted_rate_via_get_summary() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");

        tracker
            .record("large grep", "rtk grep", 1000, 100, 10)
            .expect("Failed to record large command");
        tracker
            .record("small grep", "rtk grep", 10, 9, 20)
            .expect("Failed to record small command");

        let summary = tracker.get_summary().expect("Failed to get summary");
        let (_, count, saved, savings_pct, _) = summary
            .by_command
            .iter()
            .find(|(command, _, _, _, _)| command == "rtk grep")
            .expect("rtk grep stats not found");

        assert_eq!(*count, 2);
        assert_eq!(*saved, 901);
        let expected_pct = 901.0 / 1010.0 * 100.0;
        assert!(
            (savings_pct - expected_pct).abs() < 1e-10,
            "expected weighted rate {expected_pct}, got {savings_pct}"
        );
    }

    // 17. A group whose every call has zero input reports 0%, not a division by zero
    #[test]
    fn test_by_command_zero_input_has_zero_savings_percentage() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .record("interactive command", "rtk bypass", 0, 0, 5)
            .expect("Failed to record passthrough command");

        let summary = tracker.get_summary().expect("Failed to get summary");
        let (_, _, _, savings_pct, _) = summary
            .by_command
            .iter()
            .find(|(command, _, _, _, _)| command == "rtk bypass")
            .expect("rtk bypass stats not found");

        assert_eq!(*savings_pct, 0.0);
    }

    // 18. low_savings_commands reports the same weighted rate as the `rtk gain` By Command
    // table, including net-regressing commands, and nothing for commands without input.
    //
    // `rtk ls -R`: one 95% call plus four 0% passthrough calls. Unweighted AVG(savings_pct)
    // over those five rows is 19%, under the 30% threshold, so the command would reach
    // telemetry as low-savings while `get_by_command` shows it at ~94.6% in the same
    // `rtk gain` run. Weighted, 95_000 / 100_400 ≈ 94.6%: not listed.
    // `rtk grep`: 25% on one call, then a call with no input that still printed 10 tokens.
    // Every row counts, as in `get_by_command`: (250 - 10) / 1_000 = 24%, listed at 24.
    // `rtk read`: emits more than it saves, -50%. Listed: it is the filter to fix first.
    // `rtk bypass`: never had any input. Nothing to say about its filter, not listed.
    #[test]
    fn test_low_savings_commands_matches_gain_weighted_rate() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .record("ls -R big", "rtk ls -R", 100_000, 5_000, 10)
            .expect("record big call");
        for _ in 0..4 {
            tracker
                .record("ls -R empty", "rtk ls -R", 100, 100, 5)
                .expect("record passthrough call");
        }
        tracker
            .record("grep x", "rtk grep", 1_000, 750, 5)
            .expect("record 25% call");
        tracker
            .record("grep none", "rtk grep", 0, 10, 5)
            .expect("record no-input call");
        tracker
            .record("read big.json", "rtk read", 100, 150, 5)
            .expect("record regressing call");
        tracker
            .record("interactive", "rtk bypass", 0, 0, 5)
            .expect("record zero-input call");

        let low = tracker
            .low_savings_commands(10)
            .expect("low_savings_commands");
        let listed: Vec<(&str, f64)> = low.iter().map(|(n, r)| (n.as_str(), *r)).collect();
        assert_eq!(
            listed.len(),
            2,
            "expected `rtk grep` (24%) and `rtk read` (-50%); ~94.6% weighted must not be \
             listed (unweighted AVG(savings_pct) would put it at 19%), got {listed:?}"
        );
        assert_eq!(listed[0].0, "rtk grep");
        assert!((listed[0].1 - 24.0).abs() < 1e-9, "got {listed:?}");
        assert_eq!(listed[1].0, "rtk read");
        assert!((listed[1].1 - (-50.0)).abs() < 1e-9, "got {listed:?}");

        // The figure sent to telemetry is the one `rtk gain` prints for the same command.
        let summary = tracker.get_summary().expect("get_summary");
        for (name, rate) in &low {
            let (_, _, _, gain_rate, _) = summary
                .by_command
                .iter()
                .find(|(command, _, _, _, _)| command == name)
                .unwrap_or_else(|| panic!("{name} missing from by_command"));
            assert!(
                (gain_rate - rate).abs() < 1e-9,
                "{name}: telemetry says {rate}, rtk gain says {gain_rate}"
            );
        }
    }

    // 19. avg_savings_per_command weights each command's own rate by volume (every call
    // counted, as in test 18), then averages the per-command rates without weighting: each
    // command name counts once, and a command that never had any input is not counted.
    //
    // Same rows as test 18: `rtk ls -R` ≈ 94.6% (19% if the inner aggregate were
    // AVG(savings_pct)), `rtk grep` 24%, `rtk read` -50%, `rtk bypass` skipped.
    #[test]
    fn test_avg_savings_per_command_inner_rate_is_weighted() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .record("ls -R big", "rtk ls -R", 100_000, 5_000, 10)
            .expect("record big call");
        for _ in 0..4 {
            tracker
                .record("ls -R empty", "rtk ls -R", 100, 100, 5)
                .expect("record passthrough call");
        }
        tracker
            .record("grep x", "rtk grep", 1_000, 750, 5)
            .expect("record 25% call");
        tracker
            .record("grep none", "rtk grep", 0, 10, 5)
            .expect("record no-input call");
        tracker
            .record("read big.json", "rtk read", 100, 150, 5)
            .expect("record regressing call");
        tracker
            .record("interactive", "rtk bypass", 0, 0, 5)
            .expect("record zero-input call");

        let avg = tracker
            .avg_savings_per_command()
            .expect("avg_savings_per_command");
        let ls_rate = 95_000.0 * 100.0 / 100_400.0;
        let expected = (ls_rate + 24.0 - 50.0) / 3.0;
        assert!(
            (avg - expected).abs() < 1e-6,
            "expected ({ls_rate:.1} + 24 - 50) / 3 = {expected:.1}%, got {avg:.1}% \
             (an unweighted inner AVG(savings_pct) would give (19 + 12.5 - 50) / 3 = -6.2%)"
        );
    }

    /// Three filtered commands (100 + 200 + 300 ms) plus one `rtk claude` TUI session
    /// left open for 11 hours, recorded through the passthrough path with no input (#4003).
    fn tracker_with_interactive_session() -> Tracker {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        for (ms, input) in [(100, 1_000), (200, 2_000), (300, 3_000)] {
            tracker
                .record("git status", "rtk git status", input, input / 4, ms)
                .expect("record filtered command");
        }
        tracker
            .record("claude", "rtk fallback: claude", 0, 0, 11 * 3_600_000)
            .expect("record interactive session");
        tracker
    }

    // 20. An unfiltered lifetime must not reach the exec-time aggregate or its average.
    // Commands and savings still count every row, regardless of input tokens.
    #[test]
    fn test_summary_exec_time_excludes_unfiltered_lifetimes() {
        let summary = tracker_with_interactive_session()
            .get_summary()
            .expect("Failed to get summary");

        assert_eq!(summary.total_time_ms, 600);
        assert_eq!(summary.avg_time_ms, 200);
        assert_eq!(summary.total_commands, 4);
        assert_eq!(summary.total_input, 6_000);
        assert_eq!(summary.total_saved, 4_500);
    }

    // 21. The daily / weekly / monthly breakdowns (text, JSON and CSV) apply the same rule.
    #[test]
    fn test_period_exec_time_excludes_unfiltered_lifetimes() {
        let tracker = tracker_with_interactive_session();

        let days = tracker.get_all_days().expect("get_all_days");
        let weeks = tracker.get_by_week().expect("get_by_week");
        let months = tracker.get_by_month().expect("get_by_month");
        assert_eq!((days.len(), weeks.len(), months.len()), (1, 1, 1));

        for (period, commands, total_time_ms, avg_time_ms) in [
            (
                "day",
                days[0].commands,
                days[0].total_time_ms,
                days[0].avg_time_ms,
            ),
            (
                "week",
                weeks[0].commands,
                weeks[0].total_time_ms,
                weeks[0].avg_time_ms,
            ),
            (
                "month",
                months[0].commands,
                months[0].total_time_ms,
                months[0].avg_time_ms,
            ),
        ] {
            assert_eq!(commands, 4, "{period}: every row still counts as a command");
            assert_eq!(total_time_ms, 600, "{period}: total exec time");
            assert_eq!(avg_time_ms, 200, "{period}: avg exec time");
        }
    }

    // 22. A silent filtered row keeps its timing, while canonical passthrough and fallback
    // labels remain untimed. This is the distinction required by issue #4671.
    #[test]
    fn test_timing_classification_keeps_silent_filters_out_of_unfiltered_lifetimes() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .record("grep none", "rtk grep", 0, 0, 7)
            .expect("record silent filtered command");
        tracker
            .record("grep hit", "rtk grep", 100, 80, 13)
            .expect("record ordinary filtered command");
        tracker
            .record(
                "git tag --list",
                "rtk:passthrough git tag --list",
                0,
                0,
                1_000,
            )
            .expect("record passthrough command");
        tracker
            .record("claude", "rtk fallback: claude", 0, 0, 2_000)
            .expect("record fallback command");

        let summary = tracker.get_summary().expect("get_summary");
        assert_eq!(summary.total_commands, 4);
        assert_eq!(summary.total_input, 100);
        assert_eq!(summary.total_output, 80);
        assert_eq!(summary.total_saved, 20);
        assert_eq!(summary.total_time_ms, 20);
        assert_eq!(summary.avg_time_ms, 10);

        let grep = summary
            .by_command
            .iter()
            .find(|(command, ..)| command == "rtk grep")
            .expect("rtk grep stats");
        assert_eq!(grep.1, 2, "silent rows still count as commands");
        assert_eq!(grep.4, 10, "silent filtered rows contribute to timing");

        for label in ["rtk:passthrough git tag --list", "rtk fallback: claude"] {
            let row = summary
                .by_command
                .iter()
                .find(|(command, ..)| command == label)
                .unwrap_or_else(|| panic!("{label} stats"));
            assert_eq!(row.4, 0, "{label} must remain explicitly untimed");
        }

        let days = tracker.get_all_days().expect("get_all_days");
        let weeks = tracker.get_by_week().expect("get_by_week");
        let months = tracker.get_by_month().expect("get_by_month");
        for (period, commands, total_time_ms, avg_time_ms) in [
            (
                "day",
                days[0].commands,
                days[0].total_time_ms,
                days[0].avg_time_ms,
            ),
            (
                "week",
                weeks[0].commands,
                weeks[0].total_time_ms,
                weeks[0].avg_time_ms,
            ),
            (
                "month",
                months[0].commands,
                months[0].total_time_ms,
                months[0].avg_time_ms,
            ),
        ] {
            assert_eq!(commands, 4, "{period}: every row still counts");
            assert_eq!(total_time_ms, 20, "{period}: filtered timing only");
            assert_eq!(avg_time_ms, 10, "{period}: filtered timing average");
        }
    }

    #[test]
    fn test_timing_classification_keeps_case_and_marker_boundaries_consistent() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .record("uppercase label", "RTK:passthrough git tag", 0, 0, 19)
            .expect("record uppercase ordinary label");
        tracker
            .record("near marker", "rtk:passthroughness git tag", 0, 0, 23)
            .expect("record near-prefix ordinary label");
        tracker
            .record("empty filter", "rtk grep", 0, 0, 0)
            .expect("record zero-duration filter");

        let summary = tracker.get_summary().expect("get_summary");
        assert_eq!(summary.total_time_ms, 42);
        assert_eq!(summary.avg_time_ms, 14);
        for (label, expected) in [
            ("RTK:passthrough git tag", 19),
            ("rtk:passthroughness git tag", 23),
            ("rtk grep", 0),
        ] {
            let row = summary
                .by_command
                .iter()
                .find(|(command, ..)| command == label)
                .unwrap_or_else(|| panic!("{label} stats"));
            assert_eq!(row.4, expected, "{label}: By Command timing");
        }

        let days = tracker.get_all_days().expect("get_all_days");
        let weeks = tracker.get_by_week().expect("get_by_week");
        let months = tracker.get_by_month().expect("get_by_month");
        for (period, total_time_ms, avg_time_ms) in [
            ("day", days[0].total_time_ms, days[0].avg_time_ms),
            ("week", weeks[0].total_time_ms, weeks[0].avg_time_ms),
            ("month", months[0].total_time_ms, months[0].avg_time_ms),
        ] {
            assert_eq!(total_time_ms, 42, "{period}: timing classification");
            assert_eq!(avg_time_ms, 14, "{period}: timing average");
        }
    }

    #[test]
    fn test_legacy_passthrough_labels_are_untimed_with_exact_token_boundaries() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        let untimed = [
            "rtk git zz (passthrough)",
            "rtk (passthrough)",
            "rtk x (passthrough)",
        ];
        for (index, label) in untimed.iter().enumerate() {
            assert!(!is_timed_command(label), "{label} should be untimed");
            tracker
                .record(
                    &format!("legacy {index}"),
                    label,
                    0,
                    0,
                    if *label == "rtk git zz (passthrough)" {
                        3_002
                    } else {
                        100 + index as u64
                    },
                )
                .expect("record legacy passthrough row");
        }

        for label in [
            "rtk x (passthrough) y",
            "rtk x (Passthrough)",
            "rtk x\t(passthrough)",
            "rtk x\u{a0}(passthrough)",
            "rtk x (PASSTHROUGH)",
            "rtk x (passthrough)z",
            "rtk x(passthrough)",
        ] {
            assert!(is_timed_command(label), "{label} should remain timed");
            let timed: i64 = tracker
                .conn
                .query_row(&format!("SELECT {}", timing_sql("?1")), [label], |row| {
                    row.get(0)
                })
                .expect("SQL classification");
            assert_eq!(timed, 1, "{label}: SQL should remain timed");
        }

        let summary = tracker.get_summary().expect("get_summary");
        assert_eq!(summary.total_commands, untimed.len());
        assert_eq!(summary.total_time_ms, 0);
        assert_eq!(summary.avg_time_ms, 0);
        for label in untimed {
            let row = summary
                .by_command
                .iter()
                .find(|(command, ..)| command == label)
                .unwrap_or_else(|| panic!("{label} stats"));
            assert_eq!(row.4, 0, "{label}: By Command timing");
        }

        let day = tracker.get_all_days().unwrap();
        let week = tracker.get_by_week().unwrap();
        let month = tracker.get_by_month().unwrap();
        for (period, total_time_ms, avg_time_ms) in [
            ("day", day[0].total_time_ms, day[0].avg_time_ms),
            ("week", week[0].total_time_ms, week[0].avg_time_ms),
            ("month", month[0].total_time_ms, month[0].avg_time_ms),
        ] {
            assert_eq!(total_time_ms, 0, "{period}: total exec time");
            assert_eq!(avg_time_ms, 0, "{period}: average exec time");
        }
    }

    #[test]
    fn test_bypass_and_proxy_rows_with_output_are_untimed_across_aggregates() {
        let tracker = Tracker::new_in_memory().expect("Failed to create tracker");
        tracker
            .record("git status", "rtk git status", 100, 50, 7)
            .expect("record filtered row");
        tracker
            .record("echo hi", "rtk bypass echo hi", 1, 1, 3_002)
            .expect("record bypass row");
        tracker
            .record("git log -20", "rtk proxy git log -20", 4, 4, 4_003)
            .expect("record proxy row");

        let summary = tracker.get_summary().expect("get_summary");
        assert_eq!(summary.total_commands, 3);
        assert_eq!(summary.total_input, 105);
        assert_eq!(summary.total_output, 55);
        assert_eq!(summary.total_saved, 50);
        assert_eq!(summary.total_time_ms, 7);
        assert_eq!(summary.avg_time_ms, 7);
        for label in ["rtk bypass echo hi", "rtk proxy git log -20"] {
            let row = summary
                .by_command
                .iter()
                .find(|(command, ..)| command == label)
                .unwrap_or_else(|| panic!("{label} stats"));
            assert_eq!(row.4, 0, "{label}: By Command timing");
        }

        let day = tracker.get_all_days().unwrap();
        let week = tracker.get_by_week().unwrap();
        let month = tracker.get_by_month().unwrap();
        for (period, total_time_ms, avg_time_ms) in [
            ("day", day[0].total_time_ms, day[0].avg_time_ms),
            ("week", week[0].total_time_ms, week[0].avg_time_ms),
            ("month", month[0].total_time_ms, month[0].avg_time_ms),
        ] {
            assert_eq!(total_time_ms, 7, "{period}: total exec time");
            assert_eq!(avg_time_ms, 7, "{period}: average exec time");
        }
    }

    /// A database at `to`, closed, and a read-only connection to it: SQLite
    /// refuses every write on it with SQLITE_READONLY.
    fn read_only_db_at(dir: &std::path::Path, to: SchemaVersion) -> Connection {
        let db_path = dir.join("history.db");
        seed_schema(
            &Connection::open(&db_path).expect("open should succeed"),
            to,
        );
        Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("read-only open should succeed")
    }

    fn behind_db(conn: Connection) -> Db {
        Db {
            conn,
            behind: Some("disk full".to_string()),
        }
    }

    fn behind_tracker(conn: Connection) -> Tracker {
        Tracker {
            conn: behind_db(conn),
            history_days: DEFAULT_HISTORY_DAYS,
        }
    }

    #[test]
    fn test_a_tracker_says_why_its_database_was_not_upgraded() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        let behind = behind_tracker(conn);
        assert_eq!(
            behind.not_upgraded().as_deref(),
            Some("tracking database was not upgraded: disk full")
        );

        let current = Tracker::new_in_memory().expect("in-memory tracker");
        assert_eq!(current.not_upgraded(), None);
    }

    #[test]
    fn test_behind_db_names_the_cause_of_a_missing_table() {
        let tmp = test_isolation::tempdir();
        let tracker = behind_tracker(read_only_db_at(tmp.path(), SchemaVersion::Initial));
        let err = tracker
            .attribution("pipeline", 30)
            .expect_err("engine_attribution does not exist");
        assert_eq!(
            err.to_string(),
            "no such table: engine_attribution (tracking database was not upgraded: disk full)"
        );
    }

    #[test]
    fn test_behind_db_annotates_a_missing_column() {
        let tmp = test_isolation::tempdir();
        let db_path = tmp.path().join("history.db");
        Connection::open(&db_path)
            .expect("open should succeed")
            .execute_batch("CREATE TABLE commands (id INTEGER PRIMARY KEY, timestamp TEXT);")
            .expect("old schema should seed");
        let conn =
            Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("read-only open should succeed");
        let db = behind_db(conn);
        let err = db
            .prepare("SELECT project_path FROM commands")
            .map(|_| ())
            .expect_err("project_path does not exist");
        assert_eq!(
            err.to_string(),
            "no such column: project_path (tracking database was not upgraded: disk full)"
        );
        let err = db
            .execute("INSERT INTO commands (project_path) VALUES ('x')", [])
            .expect_err("project_path does not exist");
        assert_eq!(
            err.to_string(),
            "table commands has no column named project_path (tracking database was not upgraded: disk full)"
        );
    }

    #[test]
    fn test_behind_db_leaves_other_errors_alone() {
        let tmp = test_isolation::tempdir();
        let db = behind_db(read_only_db_at(tmp.path(), SchemaVersion::Initial));
        let err = db
            .execute("INSERT INTO commands (id) VALUES (1)", [])
            .expect_err("the write is refused");
        assert!(!err.to_string().contains("was not upgraded"), "{err}");
    }

    #[test]
    fn test_current_tracker_does_not_annotate() {
        let tracker = Tracker::new_in_memory().expect("in-memory tracker");
        tracker
            .conn
            .conn
            .execute_batch("DROP TABLE engine_attribution")
            .expect("drop should succeed");
        let err = tracker
            .conn
            .execute("DELETE FROM engine_attribution", [])
            .expect_err("the table is gone");
        assert!(!err.to_string().contains("was not upgraded"), "{err}");
    }

    #[test]
    fn test_annotate_handles_a_plain_sqlite_failure() {
        // The bundled SQLite reports a prepare-time error as a `SqlInputError`,
        // so this form is only reached by building it.
        let missing = || {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                Some("no such table: x".to_string()),
            )
        };
        let conn = || Connection::open_in_memory().expect("open should succeed");

        let behind = behind_db(conn());
        assert_eq!(
            behind.annotate(missing()).to_string(),
            "no such table: x (tracking database was not upgraded: disk full)"
        );

        let current = Db {
            conn: conn(),
            behind: None,
        };
        assert_eq!(current.annotate(missing()).to_string(), "no such table: x");
    }

    #[test]
    fn test_behind_db_names_the_cause_for_query_row_too() {
        let tmp = test_isolation::tempdir();
        let db = behind_db(read_only_db_at(tmp.path(), SchemaVersion::Initial));
        let err = db
            .query_row("SELECT COUNT(*) FROM engine_attribution", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect_err("engine_attribution does not exist");
        assert_eq!(
            err.to_string(),
            "no such table: engine_attribution (tracking database was not upgraded: disk full)"
        );
    }

    #[test]
    fn test_a_reset_gives_the_migration_another_chance() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        run_schema_migrations(&conn, MigrationMode::Always).expect("migrate");
        conn.execute_batch("DROP TABLE engine_attribution")
            .expect("drop should succeed");
        let tracker = behind_tracker(conn);

        tracker.reset_all().expect("the table should be back");

        assert!(table_exists(&tracker.conn.conn, "engine_attribution"));
    }

    #[test]
    fn test_a_current_database_is_not_migrated_by_a_reset() {
        let tracker = Tracker::new_in_memory().expect("in-memory tracker");
        tracker
            .conn
            .conn
            .execute_batch("DROP TABLE engine_attribution")
            .expect("drop should succeed");

        tracker.reset_all().expect_err("the table stays missing");
    }

    /// A database whose schema is complete for what is written, like one stamped
    /// by a release, keeps recording as it did before the step that failed.
    #[test]
    fn test_a_behind_tracker_still_records() {
        let conn = Connection::open_in_memory().expect("open should succeed");
        run_schema_migrations(&conn, MigrationMode::Always).expect("migrate");
        let tracker = behind_tracker(conn);

        tracker
            .record("git status", "rtk git status", 100, 20, 5)
            .expect("the write should land");

        let rows: i64 = tracker
            .conn
            .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))
            .expect("count should be readable");
        assert_eq!(rows, 1);
    }
}
