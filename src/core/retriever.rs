//! Content-addressed recall store backing `rtk recall`.

use super::constants::RECALL_DB;
use crate::core::config::Config;
use crate::core::db::{self, DbKind, Migration, MigrationMode, Opened, Schema, Version};
use crate::core::user_dirs;
use crate::core::user_env;
use anyhow::{Context, Result};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_MAX_ENTRY_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_MAX_ENTRIES: usize = 200;
const DEFAULT_RETENTION_DAYS: u32 = 30;
pub const MIN_FAILURE_BYTES: usize = 500;
const HASH_HEX_LEN: usize = 16;
const DEFAULT_TEE_MAX_FILES: usize = 20;
const DEFAULT_TEE_MAX_FILE_SIZE: usize = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecoveryMode {
    #[default]
    Sqlite,
    Tee,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RetrieverConfig {
    pub mode: RecoveryMode,
    pub max_entry_bytes: usize,
    pub max_entries: usize,
    pub retention_days: u32,
    pub compression: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database_path: Option<PathBuf>,
    pub tee_max_files: usize,
    pub tee_max_file_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tee_directory: Option<PathBuf>,
    /// Legacy `[tee] mode = "always"`: archive successful runs too. Tee mode only.
    pub tee_on_success: bool,
}

impl Default for RetrieverConfig {
    fn default() -> Self {
        Self {
            mode: RecoveryMode::Sqlite,
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
            max_entries: DEFAULT_MAX_ENTRIES,
            retention_days: DEFAULT_RETENTION_DAYS,
            compression: true,
            database_path: None,
            tee_max_files: DEFAULT_TEE_MAX_FILES,
            tee_max_file_size: DEFAULT_TEE_MAX_FILE_SIZE,
            tee_directory: None,
            tee_on_success: false,
        }
    }
}

pub struct StoredRef {
    pub hash: String,
    pub hidden_lines: usize,
}

pub enum Stored {
    Saved(StoredRef),
    Unavailable,
    Empty,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn content_hash(command: &str, content: &[u8]) -> String {
    use base16ct::HexDisplay;
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(command.as_bytes());
    hasher.update([0u8]);
    hasher.update(content);
    format!("{:x}", HexDisplay(&hasher.finalize()[..HASH_HEX_LEN / 2]))
}

fn count_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    if *bytes.last().unwrap() == b'\n' {
        newlines
    } else {
        newlines + 1
    }
}

fn slice_from_line(bytes: &[u8], from: usize) -> &[u8] {
    if from <= 1 {
        return bytes;
    }
    let mut seen = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            seen += 1;
            if seen == from - 1 {
                return &bytes[i + 1..];
            }
        }
    }
    &[]
}

fn slice_first_lines(bytes: &[u8], n: usize) -> &[u8] {
    if n == 0 {
        return &[];
    }
    let mut seen = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            seen += 1;
            if seen == n {
                return &bytes[..=i];
            }
        }
    }
    bytes
}

fn grep_bytes(input: &[u8], pattern: &str) -> Vec<u8> {
    use regex::bytes::Regex;
    let re = Regex::new(pattern)
        .or_else(|_| Regex::new(&regex::escape(pattern)))
        .ok();
    let Some(re) = re else {
        return input.to_vec();
    };
    let mut out = Vec::new();
    for line in input.split_inclusive(|&b| b == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        if re.is_match(body) {
            out.extend_from_slice(line);
        }
    }
    out
}

fn gzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).context("gzip write")?;
    enc.finish().context("gzip finish")
}

fn gunzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    GzDecoder::new(data)
        .read_to_end(&mut out)
        .context("gunzip")?;
    Ok(out)
}

/// Erase the configured recall store without creating a missing database.
pub(crate) fn forget(cfg: &RetrieverConfig) -> Result<()> {
    let path = db_path(cfg)?;
    anyhow::ensure!(
        !path.as_os_str().is_empty(),
        "Refusing an empty recall database path"
    );
    CONN_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if matches!(&*cache, Some((cached, _, _)) if *cached == path) {
            // Release our WAL handle before unlinking, including on Windows.
            cache.take();
        }
    });
    let paths: Vec<_> = ["", "-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| {
            let mut name = path.as_os_str().to_os_string();
            name.push(suffix);
            PathBuf::from(name)
        })
        .collect();
    // A configured path may be shared or accidentally name a directory. Never
    // recurse, and do not claim erasure after merely unlinking a symlink.
    for path in &paths {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => anyhow::bail!(
                "Refusing to delete non-regular recall file: {}",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("Inspect {}", path.display())),
        }
    }
    if path.try_exists()? {
        // Untagged SQLite files are not necessarily legacy RTK stores. Probe
        // read-only before the shared opener can change permissions or WAL mode.
        let probe = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        verify_legacy_store_for_erasure(&probe)?;
        drop(probe);
        // Apply the shared ownership/open checks, but no schema steps: erasure
        // must work for old or incomplete stores without trying to repair them.
        let conn = db::open_existing_and_migrate(
            &path,
            &Schema {
                steps: &[],
                ..SCHEMA
            },
            MigrationMode::GatedByVersion,
        )
        .with_context(|| format!("Open recall store for erasure: {}", path.display()))?
        .context("Recall store disappeared before erasure; retry")?
        .conn;
        conn.busy_timeout(std::time::Duration::from_millis(250))?;
        conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; ROLLBACK;")
            .with_context(|| {
                format!(
                    "Cannot erase recall store {}; stop other RTK commands and retry",
                    path.display()
                )
            })?;
        // Windows needs this handle closed before unlink. This is a quiescence
        // check, not an interprocess erasure barrier: callers must stop writers.
        drop(conn);
    }
    for path in paths {
        // nosemgrep: filesystem-deletion
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("Delete {}", path.display())),
        }
    }
    Ok(())
}

/// An untagged store is erasable only when its stable legacy recall shape is
/// recognizable. Do not require `recalled`, which was added by a later migration.
fn verify_legacy_store_for_erasure(conn: &Connection) -> Result<()> {
    let tag: i32 = conn.pragma_query_value(None, "application_id", |row| row.get(0))?;
    let stamp: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if tag == 0 && stamp == 0 {
        let has_recall_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'recall')",
            [],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            has_recall_table,
            "Refusing to erase an unrecognized untagged database"
        );
        for column in [
            "hash",
            "command",
            "cwd",
            "exit_code",
            "created_at",
            "total_lines",
            "shown_upto",
            "byte_size",
            "truncated",
            "codec",
            "blob",
        ] {
            anyhow::ensure!(
                db::column_exists(conn, "recall", column)?,
                "Refusing to erase an unrecognized untagged database: missing recall.{column}"
            );
        }
    }
    Ok(())
}

fn db_path(cfg: &RetrieverConfig) -> Result<PathBuf> {
    if let Some(p) = user_env::var("RTK_RECALL_DB") {
        return Ok(PathBuf::from(p));
    }
    if let Some(ref p) = cfg.database_path {
        return Ok(p.clone());
    }
    // A test that names no store must never reach the developer's own: its rows
    // would ship as real usage through the telemetry ping. `user_dirs::data` answers
    // with a scratch directory in a test build.
    let base = super::user_dirs::data()
        .ok_or_else(|| anyhow::anyhow!("no local data directory available"))?;
    Ok(base.join(RECALL_DB))
}

fn open_path(path: &Path) -> Result<Opened> {
    db::open_and_migrate(path, &SCHEMA, MigrationMode::GatedByVersion)
}

/// The store at `path`, or `None` when there is none: nothing is created.
fn open_existing_path(path: &Path) -> Result<Option<Opened>> {
    db::open_existing_and_migrate(path, &SCHEMA, MigrationMode::GatedByVersion)
}

/// A fresh connection to the store, creating it if needed.
#[cfg(test)]
fn open(cfg: &RetrieverConfig) -> Result<Connection> {
    open_path(&db_path(cfg)?).map(|opened| opened.conn)
}

/// Which file a path named when its connection was opened, so a store deleted
/// and recreated at the same path is not served through the old, unlinked file.
/// Elsewhere than unix it is only whether the file exists: SQLite opens files
/// without `FILE_SHARE_DELETE` there, so a file with a connection to it can be
/// neither deleted nor replaced.
#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(not(unix))]
type FileId = ();

fn file_id(path: &Path) -> Option<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        path.exists().then_some(())
    }
}

type CachedConn = Option<(PathBuf, FileId, Opened)>;

thread_local! {
    static CONN_CACHE: std::cell::RefCell<CachedConn> =
        const { std::cell::RefCell::new(None) };
}

/// `f` on the connection. On a store that is behind, the error of a statement
/// that needs what the store lacks says why.
fn query<T>(opened: &Opened, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    f(&opened.conn).map_err(|err| SCHEMA.explain_missing(err, opened.behind.as_deref()))
}

/// Tells the user when `err` is the store lacking a table its stamp covers, which only
/// `rtk init` brings back, and only while recall is enabled.
fn hint_missing_table(cfg: &RetrieverConfig, err: &anyhow::Error) {
    if recovery_disabled_by_env() || cfg.mode == RecoveryMode::Disabled {
        return;
    }
    if let Some(msg) = db::missing_table(err) {
        eprintln!("{}", SCHEMA.repair_hint(msg));
    }
}

/// [`hint_missing_table`] for a report on the store that failed with `err`.
pub fn report_missing_table(err: &anyhow::Error) {
    hint_missing_table(&Config::load().unwrap_or_default().retriever, err);
}

/// `f` on the per-thread connection to the store at `path`. The cached
/// connection is served only while the path still names the file it was opened
/// on (one `stat`); otherwise the cache is cleared and `open` runs. `None` when
/// `open` finds no store.
fn with_cached<T>(
    path: PathBuf,
    open: impl FnOnce(&Path) -> Result<Option<Opened>>,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<Option<T>> {
    CONN_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let before = file_id(&path);
        if let Some((cached, id, opened)) = cache.as_ref()
            && *cached == path
            && before.as_ref() == Some(id)
        {
            return query(opened, f).map(Some);
        }
        *cache = None;
        let Some(opened) = open(&path)? else {
            return Ok(None);
        };
        // The path must still name the file it did before the open: one deleted
        // and recreated in between leaves this connection on the old file, which
        // is then used once and never cached. A file this open created has no
        // earlier id.
        let after = file_id(&path);
        let swapped = before.is_some() && before != after;
        let Some(id) = after.filter(|_| !swapped) else {
            return query(&opened, f).map(Some);
        };
        let (_, _, opened) = cache.insert((path, id, opened));
        query(opened, f).map(Some)
    })
}

fn with_open<T>(cfg: &RetrieverConfig, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    with_cached(db_path(cfg)?, |path| open_path(path).map(Some), f)?
        .ok_or_else(|| anyhow::anyhow!("the recall store did not open"))
}

/// `f` on the per-thread connection to the store, or `None` when there is no
/// store: unlike `with_open`, it never creates one. Every reader and the tee
/// paths, which run once per command, go through it.
fn with_existing<T>(
    cfg: &RetrieverConfig,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<Option<T>> {
    with_cached(db_path(cfg)?, open_existing_path, f)
}

/// Re-applies every step to a store that exists, for `rtk init`: the gated
/// path skips steps the stamp covers, so a table dropped by hand comes back
/// only here. A store that does not exist is not created, and there is none
/// where the platform gives no data directory. Does nothing while recall is
/// disabled (`RTK_RECALL=0`, `RTK_TEE=0` or `retriever.mode = "disabled"`). A
/// configuration that cannot be loaded is an error and the store is left alone:
/// its defaults would turn a disabled recall back on.
pub fn ensure_schema_fresh() -> Result<()> {
    let config = Config::load()
        .context("Failed to load the configuration, so the recall store is left alone")?;
    ensure_schema_fresh_with(&config.retriever)
}

fn ensure_schema_fresh_with(cfg: &RetrieverConfig) -> Result<()> {
    // `db_path` fails only for want of a data directory, so no store exists.
    replay_at(db_path(cfg).ok(), cfg)
}

/// [`ensure_schema_fresh_with`] for the store's path, when there is one.
fn replay_at(path: Option<PathBuf>, cfg: &RetrieverConfig) -> Result<()> {
    if recovery_disabled_by_env() || cfg.mode == RecoveryMode::Disabled {
        return Ok(());
    }
    let Some(path) = path else {
        return Ok(());
    };
    db::open_existing_and_migrate(&path, &SCHEMA, MigrationMode::Always).map(|_| ())
}

/// Recall-DB schema versions, stored in the SQLite `user_version` pragma. Each
/// variant names the schema change it introduced.
///
/// A new schema change is a new variant directly above `Next` with the next
/// value, its step appended to `MIGRATIONS`, and a test upgrading a database
/// stamped at the previous variant. Released values never change. The rules
/// every step follows are on `db::Schema::steps`.
#[derive(Clone, Copy, Debug)]
enum RecallSchema {
    /// `recall`, `tee_reads` and `recall_stats`, with their indexes. A new
    /// database gets `recall.recalled` here.
    Initial = 1,
    /// `recall.recalled`, for databases created before the column existed.
    Recalled = 2,
    // New schema changes go directly above this line.
    Next,
}

/// Current recall-DB schema version: the newest `RecallSchema` variant, the
/// stamp of a fully migrated database.
const SCHEMA_VERSION: i64 = RecallSchema::Next as i64 - 1;

impl Version for RecallSchema {
    fn number(self) -> i64 {
        self as i64
    }
}

/// One step per `RecallSchema`, in order: step `i` brings a database to
/// version `i + 1`.
const MIGRATIONS: &[(RecallSchema, Migration)] = &[
    (RecallSchema::Initial, migrate_initial),
    (RecallSchema::Recalled, migrate_recalled),
];

const _: () = {
    let mut i = 0;
    while i < MIGRATIONS.len() {
        assert!(
            MIGRATIONS[i].0 as i64 == i as i64 + 1,
            "MIGRATIONS must list every RecallSchema once, in order"
        );
        i += 1;
    }
    assert!(MIGRATIONS.len() as i64 == SCHEMA_VERSION);
    assert!((SCHEMA.kind as usize) < DbKind::Next as usize);
};

/// No recall stamp was ever released, so an untagged file with a stamp is a
/// tracking database.
const SCHEMA: Schema<RecallSchema> = Schema {
    kind: DbKind::Recall,
    owns_untagged_stamps: false,
    steps: MIGRATIONS,
};

fn migrate_initial(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS recall (
            hash        TEXT PRIMARY KEY,
            command     TEXT NOT NULL,
            cwd         TEXT,
            exit_code   INTEGER,
            created_at  INTEGER NOT NULL,
            total_lines INTEGER NOT NULL,
            shown_upto  INTEGER NOT NULL,
            byte_size   INTEGER NOT NULL,
            truncated   INTEGER NOT NULL,
            codec       TEXT NOT NULL,
            blob        BLOB NOT NULL,
            recalled    INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS tee_reads (
            path TEXT PRIMARY KEY
        );
        CREATE INDEX IF NOT EXISTS idx_recall_command ON recall(command, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_recall_created ON recall(created_at);
        CREATE TABLE IF NOT EXISTS recall_stats (
            slug     TEXT NOT NULL,
            mode     TEXT NOT NULL,
            elisions INTEGER NOT NULL DEFAULT 0,
            recalls  INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (slug, mode)
        );",
    )
    .context("Failed to create the recall tables")
}

fn migrate_recalled(conn: &Connection) -> Result<()> {
    db::add_column_if_missing(conn, "recall", "recalled", "INTEGER NOT NULL DEFAULT 0")
}

fn stat_family(slug: &str) -> &str {
    match slug.find(|c: char| c.is_ascii_digit()) {
        Some(i) if i > 0 && slug.as_bytes()[i - 1] == b'_' => &slug[..i - 1],
        _ => slug,
    }
}

fn strip_shortened_hash(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() == 15
        && b[8] == b'_'
        && s[9..]
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    {
        &s[..8]
    } else {
        s
    }
}

fn stat_key(slug: &str) -> String {
    let sanitized = crate::core::tee_file::sanitize_slug(slug);
    stat_family(strip_shortened_hash(&sanitized)).to_string()
}

fn bump_stat(conn: &Connection, slug: &str, mode: &str, column: &str) {
    let slug = stat_key(slug);
    let slug = slug.as_str();
    let sql = match column {
        "elisions" => {
            "INSERT INTO recall_stats (slug, mode, elisions, recalls) VALUES (?1, ?2, 1, 0)
             ON CONFLICT(slug, mode) DO UPDATE SET elisions = elisions + 1"
        }
        "recalls" => {
            "INSERT INTO recall_stats (slug, mode, elisions, recalls) VALUES (?1, ?2, 0, 1)
             ON CONFLICT(slug, mode) DO UPDATE SET recalls = recalls + 1"
        }
        _ => return,
    };
    let _ = conn.execute(sql, params![slug, mode]);
}

pub struct RecallStat {
    pub slug: String,
    pub mode: String,
    pub elisions: i64,
    pub recalls: i64,
}

fn stats_snapshot_with(cfg: &RetrieverConfig) -> Result<Vec<RecallStat>> {
    with_existing(cfg, stats_snapshot_on).map(Option::unwrap_or_default)
}

fn stats_snapshot_on(conn: &Connection) -> Result<Vec<RecallStat>> {
    let mut stmt = conn.prepare("SELECT slug, mode, elisions, recalls FROM recall_stats")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut agg: std::collections::BTreeMap<(String, String), (i64, i64)> =
        std::collections::BTreeMap::new();
    for row in rows.filter_map(|r| r.ok()) {
        let (slug, mode, elisions, recalls) = row;
        let entry = agg.entry((mode, stat_key(&slug))).or_insert((0, 0));
        entry.0 += elisions;
        entry.1 += recalls;
    }
    let mut stats: Vec<RecallStat> = agg
        .into_iter()
        .map(|((mode, slug), (elisions, recalls))| RecallStat {
            slug,
            mode,
            elisions,
            recalls,
        })
        .collect();
    stats.sort_by(|a, b| {
        a.mode
            .cmp(&b.mode)
            .then(b.elisions.cmp(&a.elisions))
            .then(a.slug.cmp(&b.slug))
    });
    Ok(stats)
}

pub fn stats_snapshot() -> Result<Vec<RecallStat>> {
    let cfg = Config::load().unwrap_or_default().retriever;
    stats_snapshot_with(&cfg)
}

/// What to tell the user when a migration of the store failed on open.
pub fn not_upgraded() -> Option<String> {
    not_upgraded_with(&Config::load().unwrap_or_default().retriever)
}

fn not_upgraded_with(cfg: &RetrieverConfig) -> Option<String> {
    with_existing(cfg, |_| Ok(())).ok()??;
    CONN_CACHE.with_borrow(|cache| {
        let (_, _, opened) = cache.as_ref()?;
        Some(SCHEMA.not_upgraded(opened.behind.as_ref()?))
    })
}

pub fn reset_stats() -> Result<()> {
    let cfg = Config::load().unwrap_or_default().retriever;
    reset_stats_with(&cfg)
}

fn reset_stats_with(cfg: &RetrieverConfig) -> Result<()> {
    // A reset needs every column, so the migration gets another chance. A step that
    // still fails stops the reset only if it left one out, and that error says why.
    if not_upgraded_with(cfg).is_some() {
        let _ = ensure_schema_fresh_with(cfg);
        // The cached connection still says it is behind: the next one will know.
        CONN_CACHE.set(None);
    }
    // A transaction that rolls back on drop: the connection outlives this call.
    with_existing(cfg, |conn| {
        let tx = conn
            .unchecked_transaction()
            .context("Failed to start the recall stats reset")?;
        tx.execute_batch(
            "DELETE FROM recall_stats;
             DELETE FROM tee_reads;
             UPDATE recall SET recalled = 0;",
        )
        .context("Failed to clear recall stats")?;
        tx.commit()
            .context("Failed to commit the recall stats reset")
    })
    .map(|_| ())
}

pub fn record_tee_elision(cfg: &RetrieverConfig, slug: &str) {
    if cfg.mode == RecoveryMode::Disabled {
        return;
    }
    // Never create the store from the tee path: choosing tee must leave no
    // sqlite artifact behind. Stats are recorded only into an existing store.
    let _ = with_existing(cfg, |conn| {
        bump_stat(conn, slug, "tee", "elisions");
        Ok(())
    });
}

fn mark_recalled(conn: &Connection, hash: &str, command: &str) {
    let changed = conn
        .execute(
            "UPDATE recall SET recalled = 1 WHERE hash = ?1 AND recalled = 0",
            params![hash],
        )
        .unwrap_or(0);
    if changed > 0 {
        bump_stat(conn, command, "sqlite", "recalls");
    }
}

fn record_tee_recall_on(conn: &Connection, slug: &str, path: &str) {
    let inserted = conn
        .execute(
            "INSERT OR IGNORE INTO tee_reads (path) VALUES (?1)",
            params![path],
        )
        .unwrap_or(0);
    if inserted > 0 {
        bump_stat(conn, slug, "tee", "recalls");
        let _ = conn.execute(
            "DELETE FROM tee_reads WHERE rowid NOT IN (
                SELECT rowid FROM tee_reads ORDER BY rowid DESC LIMIT 500
            )",
            [],
        );
    }
}

pub(crate) fn recovery_disabled_by_env() -> bool {
    matches!(user_env::var("RTK_RECALL").as_deref(), Some("0"))
        || matches!(user_env::var("RTK_TEE").as_deref(), Some("0"))
}

fn record_tee_recall_with(cfg: &RetrieverConfig, slug: &str, path: &str) {
    if recovery_disabled_by_env() || cfg.mode == RecoveryMode::Disabled {
        return;
    }
    let _ = with_existing(cfg, |conn| {
        record_tee_recall_on(conn, slug, path);
        Ok(())
    });
}

pub fn record_tee_recall(slug: &str, path: &str) {
    let cfg = Config::load().unwrap_or_default().retriever;
    record_tee_recall_with(&cfg, slug, path);
}

fn evict(conn: &Connection, cfg: &RetrieverConfig, keep_hash: &str) {
    if cfg.retention_days > 0 {
        let cutoff = now_secs() - (cfg.retention_days as i64) * 86_400;
        let _ = conn.execute(
            "DELETE FROM recall WHERE created_at < ?1 AND hash != ?2",
            params![cutoff, keep_hash],
        );
    }
    if cfg.max_entries > 0 {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM recall", [], |r| r.get(0))
            .unwrap_or(0);
        let excess = count - cfg.max_entries as i64;
        if excess > 0 {
            let _ = conn.execute(
                "DELETE FROM recall WHERE rowid IN (
                    SELECT rowid FROM recall WHERE hash != ?2
                    ORDER BY created_at ASC, rowid ASC LIMIT ?1
                )",
                params![excess, keep_hash],
            );
        }
    }
}

#[cfg(feature = "engine")]
pub fn trim_family(cfg: &RetrieverConfig, prefix: &str, keep: usize) {
    let _ = with_open(cfg, |conn| {
        conn.execute(
            "DELETE FROM recall WHERE rowid IN (
                SELECT rowid FROM recall WHERE command LIKE ?1 || '%'
                ORDER BY created_at DESC, rowid DESC LIMIT -1 OFFSET ?2
            )",
            params![prefix, keep as i64],
        )?;
        Ok(())
    });
}

pub fn store(
    cfg: &RetrieverConfig,
    content: &[u8],
    command: &str,
    exit_code: Option<i32>,
    shown_upto: usize,
) -> Stored {
    if content.is_empty() {
        return Stored::Empty;
    }
    match store_inner(cfg, content, command, exit_code, shown_upto.max(1)) {
        Ok(r) => Stored::Saved(r),
        Err(e) => {
            hint_missing_table(cfg, &e);
            Stored::Unavailable
        }
    }
}

fn store_inner(
    cfg: &RetrieverConfig,
    content: &[u8],
    command: &str,
    exit_code: Option<i32>,
    shown_upto: usize,
) -> Result<StoredRef> {
    let cap = cfg.max_entry_bytes;
    let cut_at_line = |slice: &[u8]| {
        slice[..cap]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(cap)
    };
    // Over the cap the store keeps the hidden tail rather than the prefix the
    // agent already saw, so the hint can never promise more than recall returns.
    let (payload, stored_shown_upto, truncated) = if content.len() <= cap {
        (content, shown_upto, false)
    } else if shown_upto > 1 {
        let hidden = slice_from_line(content, shown_upto);
        if hidden.len() > cap {
            (&hidden[..cut_at_line(hidden)], 1, true)
        } else {
            (hidden, 1, true)
        }
    } else {
        (&content[..cut_at_line(content)], 1, true)
    };
    let total_lines = count_lines(payload);
    let shown_upto = stored_shown_upto;
    let hash = content_hash(command, content);
    let (blob, codec): (Vec<u8>, &str) = if cfg.compression {
        match gzip(payload) {
            Ok(z) => (z, "gzip"),
            Err(_) => (payload.to_vec(), "raw"),
        }
    } else {
        (payload.to_vec(), "raw")
    };
    let cwd = user_dirs::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    with_open(cfg, |conn| {
        conn.execute(
        "INSERT INTO recall
         (hash, command, cwd, exit_code, created_at, total_lines, shown_upto, byte_size, truncated, codec, blob)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(hash) DO UPDATE SET
             command = excluded.command,
             cwd = excluded.cwd,
             exit_code = excluded.exit_code,
             created_at = excluded.created_at,
             total_lines = excluded.total_lines,
             shown_upto = excluded.shown_upto,
             byte_size = excluded.byte_size,
             truncated = excluded.truncated,
             codec = excluded.codec,
             blob = excluded.blob",
        params![
            hash,
            command,
            cwd,
            exit_code,
            now_secs(),
            total_lines as i64,
            shown_upto as i64,
            content.len() as i64,
            truncated as i64,
            codec,
            blob
        ],
    )
    .context("insert recall row")?;
        bump_stat(conn, command, "sqlite", "elisions");
        evict(conn, cfg, &hash);

        Ok(StoredRef {
            hash: hash.clone(),
            hidden_lines: total_lines.saturating_sub(shown_upto.saturating_sub(1)),
        })
    })
}

/// Count bytes actually accepted by stdout, including a partial write before an
/// error. Token estimates use exactly those bytes, never the full stored blob.
fn emit_recall(writer: &mut impl Write, output: &[u8]) -> (usize, std::io::Result<()>) {
    let mut written = 0;
    while written < output.len() {
        match writer.write(&output[written..]) {
            Ok(0) => return (written, Err(std::io::ErrorKind::WriteZero.into())),
            Ok(n) => written += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return (written, Err(e)),
        }
    }
    (written, writer.flush())
}

#[derive(Debug)]
struct Row {
    shown_upto: usize,
    truncated: bool,
    codec: String,
    blob: Vec<u8>,
    command: String,
    hash: String,
}

fn map_row(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    Ok(Row {
        shown_upto: r.get::<_, i64>(0)? as usize,
        truncated: r.get::<_, i64>(1)? != 0,
        codec: r.get(2)?,
        blob: r.get(3)?,
        command: r.get(4)?,
        hash: r.get(5)?,
    })
}

const SELECT_COLS: &str = "shown_upto, truncated, codec, blob, command, hash";

fn load_by_hash(conn: &Connection, hash: &str) -> Result<Option<Row>> {
    let exact = format!("SELECT {SELECT_COLS} FROM recall WHERE hash = ?1");
    if let Some(row) = conn.query_row(&exact, params![hash], map_row).optional()? {
        return Ok(Some(row));
    }
    let mut stmt = conn.prepare(
        "SELECT hash FROM recall WHERE substr(hash, 1, length(?1)) = ?1 ORDER BY hash ASC",
    )?;
    let candidates: Vec<String> = stmt
        .query_map(params![hash], |r| r.get(0))?
        .filter_map(|r| r.ok())
        .collect();
    match candidates.as_slice() {
        [] => Ok(None),
        [only] => {
            let sql = format!("SELECT {SELECT_COLS} FROM recall WHERE hash = ?1");
            Ok(conn.query_row(&sql, params![only], map_row).optional()?)
        }
        many => anyhow::bail!(
            "ambiguous hash prefix '{hash}': matches {}",
            many.join(", ")
        ),
    }
}

fn decode(row: &Row) -> Result<Vec<u8>> {
    match row.codec.as_str() {
        "gzip" => gunzip(&row.blob),
        _ => Ok(row.blob.clone()),
    }
}

/// What `rtk recall <hash>` would print, without the printing: a test that
/// follows a recovery hint sees what a caller following it sees, down to the
/// entry's own `shown_upto`, which is where the command starts reading.
#[cfg(test)]
pub(crate) fn recalled_content(hash: &str) -> Option<String> {
    let cfg = Config::load().unwrap_or_default().retriever;
    with_existing(&cfg, |conn| {
        let row = load_by_hash(conn, hash)?.context("no matching entry")?;
        let full = decode(&row)?;
        Ok(String::from_utf8(
            slice_from_line(&full, row.shown_upto).to_vec(),
        )?)
    })
    .ok()
    .flatten()
}

pub struct RecallArgs<'a> {
    pub hash: Option<&'a str>,
    pub full: bool,
    pub from: Option<usize>,
    pub lines: Option<usize>,
    pub grep: Option<&'a str>,
    pub list: bool,
}

/// What a failure to reach the store is reported as, unlike a failure on an entry
/// in a store that is there.
const UNAVAILABLE: &str = "store unavailable";

pub fn run_recall(args: RecallArgs) -> Result<i32> {
    if args.hash.is_none() && !args.list {
        eprintln!("rtk recall: provide a <hash> (from a recovery hint) or --list");
        return Ok(2);
    }
    let cfg = Config::load().unwrap_or_default().retriever;
    let recalled = db_path(&cfg).context(UNAVAILABLE).and_then(|path| {
        with_cached(
            path,
            |path| open_existing_path(path).context(UNAVAILABLE),
            |conn| recall_from(conn, &args, &mut std::io::stdout().lock()),
        )
    });
    match recalled {
        Ok(Some(code)) => Ok(code),
        Ok(None) => {
            if args.list {
                println!("(no recall entries)");
                return Ok(0);
            }
            eprintln!("rtk recall: no matching entry (try `rtk recall --list`)");
            Ok(1)
        }
        Err(e) => {
            hint_missing_table(&cfg, &e);
            eprintln!("rtk recall: {e:#}");
            Ok(1)
        }
    }
}

fn recall_from(conn: &Connection, args: &RecallArgs, writer: &mut impl Write) -> Result<i32> {
    if args.list {
        return list_entries(conn);
    }

    // `args.list` returned above and the usage guard rejected a missing hash,
    // so a hash is present here.
    let Some(hash) = args.hash.as_ref() else {
        return Ok(2);
    };
    let Some(row) = load_by_hash(conn, hash)? else {
        eprintln!("rtk recall: no matching entry (try `rtk recall --list`)");
        return Ok(1);
    };

    let full = decode(&row)?;
    let sliced: Vec<u8> = if args.full {
        full.clone()
    } else if let Some(n) = args.from {
        slice_from_line(&full, n).to_vec()
    } else if let Some(n) = args.lines {
        slice_first_lines(&full, n).to_vec()
    } else {
        slice_from_line(&full, row.shown_upto).to_vec()
    };
    let out = match args.grep {
        Some(pat) => {
            if regex::bytes::Regex::new(pat).is_err() {
                eprintln!(
                    "rtk recall: note: --grep pattern is not a valid regex, matching it literally"
                );
            }
            grep_bytes(&sliced, pat)
        }
        None => sliced,
    };

    if out.is_empty() && row.truncated && args.grep.is_none() {
        eprintln!(
            "rtk recall: the requested lines were lost — this entry was stored truncated at the cap in force at the time"
        );
        return Ok(1);
    }
    let (emitted, result) = emit_recall(writer, &out);
    if (result.is_ok() || emitted > 0)
        && let Ok(tracker) = super::tracking::Tracker::new()
    {
        let _ = tracker.record_recall_event(emitted, None, None);
    }
    result.context("write recalled output")?;
    mark_recalled(conn, &row.hash, &row.command);

    if row.truncated {
        eprintln!(
            "rtk recall: note: this entry was stored truncated (output exceeded the cap in force at the time)"
        );
    }
    Ok(0)
}

fn list_entries(conn: &Connection) -> Result<i32> {
    let mut stmt = conn.prepare(
        "SELECT hash, command, total_lines, shown_upto, exit_code, truncated, byte_size \
         FROM recall ORDER BY created_at DESC LIMIT 50",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
        ))
    })?;

    println!(
        "{:<18} {:<26} {:>7} {:>7} {:>9} {:>5} TRUNC",
        "HASH", "COMMAND", "LINES", "HIDDEN", "ORIG", "EXIT"
    );
    let mut n = 0;
    for row in rows {
        let (hash, command, total, shown, exit, truncated, byte_size) = row?;
        let hidden = total.saturating_sub(shown.saturating_sub(1)).max(0);
        let cmd = if command.chars().count() > 26 {
            let head: String = command.chars().take(25).collect();
            format!("{head}…")
        } else {
            command
        };
        println!(
            "{:<18} {:<26} {:>7} {:>7} {:>9} {:>5} {}",
            hash,
            cmd,
            total,
            hidden,
            crate::core::utils::format_tokens(byte_size.max(0) as usize),
            exit.map(|e| e.to_string()).unwrap_or_else(|| "-".into()),
            if truncated != 0 { "yes" } else { "" }
        );
        n += 1;
    }
    if n == 0 {
        println!("(no recall entries)");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::testing::{application_id, user_version};
    use crate::core::tracking;

    #[test]
    fn test_forget_rejects_an_empty_database_path() {
        let cfg = RetrieverConfig::default();
        let error =
            user_env::with_vars(&[("RTK_RECALL_DB", Some(""))], || forget(&cfg)).unwrap_err();
        assert!(error.to_string().contains("empty recall database path"));
    }

    #[test]
    fn test_forget_preserves_a_database_owned_by_another_application() {
        for (tag, stamp) in [
            (DbKind::Tracking.application_id(), 1),
            (0x12345678, 0),
            (0, 1),
            (0, 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = temp_cfg(dir.path());
            let path = db_path(&cfg).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE keep_me (value TEXT); INSERT INTO keep_me VALUES ('private');",
            )
            .unwrap();
            conn.pragma_update(None, "application_id", tag).unwrap();
            conn.pragma_update(None, "user_version", stamp).unwrap();
            drop(conn);
            let before = std::fs::read(&path).unwrap();
            assert!(forget(&cfg).is_err(), "foreign tag {tag}, stamp {stamp}");
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn test_forget_erases_legacy_and_newer_owned_stores_without_migrating() {
        for (tag, stamp) in [
            (0, 0),
            (DbKind::Recall.application_id(), SCHEMA_VERSION + 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = temp_cfg(dir.path());
            let path = db_path(&cfg).unwrap();
            if tag == 0 {
                seed_unversioned_db(&path);
            }
            let conn = Connection::open(&path).unwrap();
            // Tagged stores need no complete schema or successful migration.
            conn.execute_batch("CREATE TABLE private_output (value TEXT);")
                .unwrap();
            conn.pragma_update(None, "application_id", tag).unwrap();
            conn.pragma_update(None, "user_version", stamp).unwrap();
            drop(conn);
            forget(&cfg).unwrap();
            assert!(!path.exists());
        }
    }

    #[test]
    fn test_forget_rejects_an_untagged_partial_recall_lookalike() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE recall (hash TEXT PRIMARY KEY, command TEXT);")
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(forget(&cfg).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!path.with_extension("db-wal").exists());
    }

    #[test]
    fn test_forget_then_recreate_uses_new_cached_connection() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        store_inner(&cfg, b"first", "before", Some(0), 1).unwrap();
        forget(&cfg).unwrap();
        store_inner(&cfg, b"second", "after", Some(0), 1).unwrap();
        let conn = open(&cfg).unwrap();
        assert_eq!(application_id(&conn), DbKind::Recall.application_id());
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        let commands: Vec<String> = conn
            .prepare("SELECT command FROM recall")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(commands, ["after"]);
    }

    #[test]
    fn test_forget_closes_cached_store_without_recreating_it() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        store_inner(&cfg, b"private output\n", "cmd", Some(1), 1).unwrap();
        forget(&cfg).unwrap();
        assert!(!db_path(&cfg).unwrap().exists());
        assert!(stats_snapshot_with(&cfg).unwrap().is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        forget(&cfg).unwrap();
    }

    #[test]
    fn test_forget_removes_orphan_sidecars_and_preserves_neighbors() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).unwrap();
        for suffix in ["-wal", "-shm", "-journal", ".backup"] {
            std::fs::write(
                path.with_file_name(format!("recall_test.db{suffix}")),
                "secret",
            )
            .unwrap();
        }
        forget(&cfg).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["recall_test.db.backup"]);
    }

    #[test]
    fn test_forget_respects_environment_override() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let configured = db_path(&cfg).unwrap();
        let overridden = dir.path().join("override.sqlite");
        drop(open(&cfg).unwrap());
        user_env::with_path("RTK_RECALL_DB", Some(&overridden), || {
            drop(open(&cfg).unwrap());
            forget(&cfg)
        })
        .unwrap();
        assert!(!overridden.exists());
        assert!(configured.exists());
    }

    #[test]
    fn test_forget_refuses_busy_wal_store_without_unlinking_it() {
        for transaction in ["BEGIN IMMEDIATE", "BEGIN; SELECT * FROM recall"] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = temp_cfg(dir.path());
            store_inner(&cfg, b"private output", "cmd", Some(1), 1).unwrap();
            let other = open(&cfg).unwrap();
            other.execute_batch(transaction).unwrap();
            let error = forget(&cfg).unwrap_err();
            assert!(error.to_string().contains("stop other RTK commands"));
            assert!(db_path(&cfg).unwrap().exists());
            assert!(dir.path().join("recall_test.db-wal").exists());
            drop(other);
            forget(&cfg).unwrap();
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn test_forget_never_removes_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("keep"), "unrelated").unwrap();
        assert!(forget(&cfg).is_err());
        assert!(path.join("keep").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_forget_rejects_symlinks_without_touching_the_target() {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let dir = tempfile::tempdir().unwrap();
            let cfg = temp_cfg(dir.path());
            if !suffix.is_empty() {
                // Start with a self-contained fixture even when a close retains the WAL.
                open(&cfg)
                    .unwrap()
                    .execute_batch("PRAGMA journal_mode=DELETE;")
                    .unwrap();
            }
            let target = dir.path().join("unrelated");
            std::fs::write(&target, "keep").unwrap();
            let link = dir.path().join(format!("recall_test.db{suffix}"));
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(forget(&cfg).is_err());
            assert!(db_path(&cfg).unwrap().exists());
            assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_to_string(target).unwrap(), "keep");
        }
    }

    fn temp_cfg(dir: &std::path::Path) -> RetrieverConfig {
        RetrieverConfig {
            database_path: Some(dir.join("recall_test.db")),
            ..RetrieverConfig::default()
        }
    }

    #[test]
    fn recall_writer_retries_interrupted_and_reports_write_zero_and_flush_errors() {
        struct Writer {
            written: Vec<u8>,
            interrupt: bool,
            zero: bool,
            fail_flush: bool,
        }
        impl Write for Writer {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if std::mem::take(&mut self.interrupt) {
                    return Err(std::io::ErrorKind::Interrupted.into());
                }
                if self.zero {
                    return Ok(0);
                }
                self.written.extend_from_slice(data);
                Ok(data.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_flush {
                    Err(std::io::ErrorKind::BrokenPipe.into())
                } else {
                    Ok(())
                }
            }
        }
        let mut writer = Writer {
            written: Vec::new(),
            interrupt: true,
            zero: false,
            fail_flush: false,
        };
        let output = b"a\xff\n";
        let (emitted, outcome) = emit_recall(&mut writer, output);
        outcome.expect("retry interrupted write");
        assert_eq!(emitted, output.len());
        assert_eq!(writer.written, output);

        writer.zero = true;
        let (emitted, outcome) = emit_recall(&mut writer, b"not written");
        assert_eq!(emitted, 0);
        assert_eq!(outcome.unwrap_err().kind(), std::io::ErrorKind::WriteZero);

        writer.zero = false;
        writer.fail_flush = true;
        let (emitted, outcome) = emit_recall(&mut writer, b"flush fails");
        assert_eq!(emitted, 11);
        assert_eq!(outcome.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn recall_records_only_the_partial_output_and_propagates_the_write_error() {
        struct PartialWriter(usize);

        impl Write for PartialWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                let accepted = self.0.min(data.len());
                self.0 -= accepted;
                Ok(accepted)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                panic!("a failed write should not flush")
            }
        }

        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"first\nsecond\n", "test", Some(0), 1)
            .expect("the entry should be stored");
        let conn = open(&cfg).expect("the store should open");
        let args = RecallArgs {
            hash: Some(&stored.hash),
            full: true,
            from: None,
            lines: None,
            grep: None,
            list: false,
        };
        user_env::with_path("RTK_DB_PATH", Some(dir.path().join("tracking.db")), || {
            let error =
                recall_from(&conn, &args, &mut PartialWriter(5)).expect_err("partial write");
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .expect("the write error should be propagated")
                    .kind(),
                std::io::ErrorKind::BrokenPipe
            );
            let tracker = tracking::Tracker::new().expect("tracking");
            let events = tracker
                .recall_event_history(10, None)
                .expect("events should be readable");
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].emitted_bytes, 5);
            assert_eq!(events[0].output_tokens, 2);
            assert!(events[0].invoking_id.is_some());
            assert!(events[0].source_capture_id.is_none());
        });
        let recalled: i64 = conn
            .query_row(
                "SELECT recalled FROM recall WHERE hash = ?1",
                params![stored.hash],
                |row| row.get(0),
            )
            .expect("the entry should still exist");
        assert_eq!(recalled, 0, "a failed write must not count as a recall");
    }

    #[test]
    fn recall_still_emits_when_tracking_is_unavailable_or_rejects_the_event() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"first\nsecond\n", "test", Some(0), 1)
            .expect("the entry should be stored");
        let conn = open(&cfg).expect("the store should open");
        let args = RecallArgs {
            hash: Some(&stored.hash),
            full: true,
            from: None,
            lines: None,
            grep: None,
            list: false,
        };

        // A tracking path whose parent is a regular file cannot be created.
        let not_a_dir = dir.path().join("not-a-dir");
        std::fs::write(&not_a_dir, b"").expect("file should be written");
        user_env::with_path("RTK_DB_PATH", Some(not_a_dir.join("history.db")), || {
            assert!(tracking::Tracker::new().is_err());
            let mut out = Vec::new();
            assert_eq!(
                recall_from(&conn, &args, &mut out).expect("recall without tracking"),
                0
            );
            assert_eq!(out, b"first\nsecond\n");
        });
        let recalled: i64 = conn
            .query_row(
                "SELECT recalled FROM recall WHERE hash = ?1",
                params![stored.hash],
                |row| row.get(0),
            )
            .expect("the entry should still exist");
        assert_eq!(recalled, 1, "a delivered recall counts");

        // A tracking database that refuses the recall event. That recall_from
        // attempts the insert after a successful write is pinned by
        // `repeated_filtered_reads_count_actual_stdout_and_stay_unattributed`.
        let tracking_db = dir.path().join("tracking.db");
        user_env::with_path("RTK_DB_PATH", Some(tracking_db.clone()), || {
            drop(tracking::Tracker::new().expect("tracking should initialize"));
            Connection::open(&tracking_db)
                .expect("tracking should open")
                .execute_batch(
                    "CREATE TRIGGER reject_recall_events BEFORE INSERT ON recall_events
                     BEGIN SELECT RAISE(ABORT, 'rejected'); END;",
                )
                .expect("trigger should be created");
            tracking::Tracker::new()
                .expect("tracking should open")
                .record_recall_event(1, None, None)
                .expect_err("the trigger should reject a recall event");
            let mut out = Vec::new();
            assert_eq!(
                recall_from(&conn, &args, &mut out).expect("recall despite a rejected event"),
                0
            );
            assert_eq!(out, b"first\nsecond\n");
            let events: i64 = Connection::open(&tracking_db)
                .expect("tracking should open")
                .query_row("SELECT COUNT(*) FROM recall_events", [], |row| row.get(0))
                .expect("events should be countable");
            assert_eq!(events, 0, "the trigger must have rejected the event");
        });
    }

    #[test]
    fn test_reset_stats_clears_counters_and_lets_reads_count_again() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"a\nb\nc\n", "vitest", Some(1), 1).unwrap();
        let conn = open(&cfg).unwrap();
        mark_recalled(&conn, &stored.hash, "vitest");
        record_tee_recall_on(&conn, "vitest", "/tmp/vitest.log");
        assert!(!stats_snapshot_with(&cfg).unwrap().is_empty());

        drop(conn);
        reset_stats_with(&cfg).unwrap();
        assert!(
            stats_snapshot_with(&cfg).unwrap().is_empty(),
            "reset must zero every counter"
        );

        let conn = open(&cfg).unwrap();
        mark_recalled(&conn, &stored.hash, "vitest");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let s = stats
            .iter()
            .find(|s| s.slug == "vitest" && s.mode == "sqlite")
            .expect("a read after the reset counts again");
        assert_eq!(s.recalls, 1);
    }

    #[test]
    fn test_reset_stats_keeps_the_stored_output_recoverable() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"a\nb\nc\n", "vitest", Some(1), 1).unwrap();
        reset_stats_with(&cfg).unwrap();
        let conn = open(&cfg).unwrap();
        assert!(
            load_by_hash(&conn, &stored.hash).unwrap().is_some(),
            "reset clears counters, never the recoverable output"
        );
    }

    #[test]
    fn test_reset_stats_never_creates_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        reset_stats_with(&cfg).unwrap();
        assert!(!cfg.database_path.as_ref().unwrap().exists());
    }

    #[test]
    fn test_count_lines() {
        assert_eq!(count_lines(b""), 0);
        assert_eq!(count_lines(b"abc"), 1);
        assert_eq!(count_lines(b"a\nb\nc"), 3);
        assert_eq!(count_lines(b"a\nb\nc\n"), 3);
        assert_eq!(count_lines(b"\n"), 1);
    }

    #[test]
    fn test_slice_from_line() {
        let b = b"l1\nl2\nl3\n";
        assert_eq!(slice_from_line(b, 1), b);
        assert_eq!(slice_from_line(b, 2), b"l2\nl3\n");
        assert_eq!(slice_from_line(b, 3), b"l3\n");
        assert_eq!(slice_from_line(b, 4), b"");
        assert_eq!(slice_from_line(b, 99), b"");
    }

    #[test]
    fn test_slice_first_lines() {
        let b = b"l1\nl2\nl3\n";
        assert_eq!(slice_first_lines(b, 0), b"");
        assert_eq!(slice_first_lines(b, 1), b"l1\n");
        assert_eq!(slice_first_lines(b, 2), b"l1\nl2\n");
        assert_eq!(slice_first_lines(b, 99), b);
    }

    #[test]
    fn test_content_hash_deterministic() {
        let a = content_hash("cmd", b"output");
        assert_eq!(a, content_hash("cmd", b"output"));
        assert_eq!(a.len(), HASH_HEX_LEN);
        assert_ne!(a, content_hash("cmd2", b"output"));
        assert_ne!(a, content_hash("cmd", b"output2"));
    }

    #[test]
    fn test_store_keeps_outputs_sharing_a_48_bit_hash_prefix() {
        // SHA-256("cmd\0out-25833387") and SHA-256("cmd\0out-36334097") both
        // start with 4ce95baf880e.
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let first = store_inner(&cfg, b"out-25833387", "cmd", Some(1), 1).unwrap();
        let second = store_inner(&cfg, b"out-36334097", "cmd", Some(1), 1).unwrap();
        assert_eq!(first.hash, "4ce95baf880ee759");
        assert_eq!(second.hash, "4ce95baf880e306f");

        let conn = open(&cfg).unwrap();
        for (stored, content) in [(&first, b"out-25833387"), (&second, b"out-36334097")] {
            let row = load_by_hash(&conn, &stored.hash).unwrap().expect("row");
            assert_eq!(decode(&row).unwrap(), content);
        }
    }

    #[test]
    fn test_12_char_hint_resolves_after_the_same_output_is_stored_again() {
        // A row stored before the key was widened keeps its 12-char key; the
        // same output stored again gets the 16-char key that starts with it.
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"same output", "cmd", Some(1), 1).unwrap();
        let conn = open(&cfg).unwrap();
        let old = &stored.hash[..12];
        conn.execute(
            "UPDATE recall SET hash = ?1 WHERE hash = ?2",
            params![old, stored.hash],
        )
        .unwrap();
        let again = store_inner(&cfg, b"same output", "cmd", Some(1), 1).unwrap();
        assert_ne!(again.hash, old);

        for hint in [old, again.hash.as_str()] {
            let row = load_by_hash(&conn, hint).unwrap().expect("row");
            assert_eq!(row.hash, hint);
            assert_eq!(decode(&row).unwrap(), b"same output");
        }
    }

    #[test]
    fn test_grep_match_all_roundtrips_byte_exact() {
        let input = b"a\nb\nc\n".to_vec();
        assert_eq!(grep_bytes(&input, "^"), input);
        let no_trailing = b"a\nb\nno-eol".to_vec();
        assert_eq!(grep_bytes(&no_trailing, "^"), no_trailing);
    }

    #[test]
    fn test_grep_bytes() {
        let input = b"alpha\nbeta\ngamma\n";
        assert_eq!(grep_bytes(input, "et"), b"beta\n");
        assert_eq!(grep_bytes(input, "^g"), b"gamma\n");
    }

    #[test]
    fn test_gzip_roundtrip_arbitrary_bytes() {
        let cases: Vec<Vec<u8>> = vec![
            b"hello\n".to_vec(),
            vec![0xff, 0xfe, 0x00, 0x01, 0x80],
            b"crlf\r\nline\r\n".to_vec(),
            b"lone\rcr".to_vec(),
            "emoji😀漢字".as_bytes().to_vec(),
            b"no trailing newline".to_vec(),
            (0u8..=255).collect(),
        ];
        for c in cases {
            let z = gzip(&c).expect("gzip");
            assert_eq!(gunzip(&z).expect("gunzip"), c, "gzip must be byte-exact");
        }
    }

    #[test]
    fn test_store_fetch_byte_faithful() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let mut nasty = Vec::new();
        nasty.extend_from_slice(b"line1\r\n");
        nasty.extend_from_slice(&[0xff, 0x00, 0xfe]);
        nasty.extend_from_slice("漢字\n".as_bytes());
        nasty.extend_from_slice(b"no-eol-tail");

        let stored = store_inner(&cfg, &nasty, "nasty-cmd", Some(0), 1).expect("store");
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().expect("row");
        assert_eq!(
            decode(&row).unwrap(),
            nasty,
            "stored bytes must round-trip exactly"
        );
    }

    #[test]
    fn test_store_fetch_raw_codec() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            compression: false,
            ..temp_cfg(dir.path())
        };
        let data = vec![0u8, 1, 2, 255, b'\n', b'x'];
        let stored = store_inner(&cfg, &data, "c", Some(0), 1).unwrap();
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        assert_eq!(row.codec, "raw");
        assert_eq!(decode(&row).unwrap(), data);
    }

    #[test]
    fn test_delta_recall_returns_only_missed() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let content = b"i1\ni2\ni3\ni4\ni5\n";
        let stored = store_inner(&cfg, content, "list", Some(0), 3).unwrap();
        assert_eq!(stored.hidden_lines, 3);
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        let full = decode(&row).unwrap();
        assert_eq!(slice_from_line(&full, row.shown_upto), b"i3\ni4\ni5\n");
    }

    #[test]
    fn test_truncation_cap_flagged() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entry_bytes: 10,
            ..temp_cfg(dir.path())
        };
        let big = vec![b'a'; 100];
        let stored = store_inner(&cfg, &big, "big", Some(0), 1).unwrap();
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        assert!(row.truncated);
        assert_eq!(decode(&row).unwrap().len(), 10);
    }

    #[test]
    fn test_hidden_lines_equal_recallable_lines_under_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entry_bytes: 200,
            ..temp_cfg(dir.path())
        };
        let content: Vec<u8> = (0..100)
            .flat_map(|i| format!("line {i:03} padding\n").into_bytes())
            .collect();
        let stored = store_inner(&cfg, &content, "cmd", None, 5).unwrap();
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        let recallable = count_lines(slice_from_line(&decode(&row).unwrap(), row.shown_upto));
        assert_eq!(
            stored.hidden_lines, recallable,
            "the hint must promise exactly what recall can return"
        );
    }

    #[test]
    fn test_truncation_prefers_hidden_over_already_shown() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entry_bytes: 400,
            ..temp_cfg(dir.path())
        };
        let content: Vec<u8> = (0..200)
            .flat_map(|i| format!("line {i:03} padding padding\n").into_bytes())
            .collect();
        let stored = store_inner(&cfg, &content, "cmd", None, 150).unwrap();
        assert!(
            stored.hidden_lines > 0,
            "a cap that cannot hold the shown prefix must still store the hidden tail"
        );
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        let delta = slice_from_line(&decode(&row).unwrap(), row.shown_upto).to_vec();
        assert_eq!(
            count_lines(&delta),
            stored.hidden_lines,
            "promise must equal what recall returns"
        );
        assert!(
            String::from_utf8_lossy(&delta).starts_with("line 149"),
            "stored window must begin at the first hidden line, got: {}",
            String::from_utf8_lossy(&delta[..30.min(delta.len())])
        );
    }

    #[test]
    fn test_list_reports_true_size_not_just_stored() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entry_bytes: 400,
            ..temp_cfg(dir.path())
        };
        let content: Vec<u8> = (0..300)
            .flat_map(|i| format!("line {i:03} padding padding\n").into_bytes())
            .collect();
        let stored = store_inner(&cfg, &content, "cmd", None, 20).unwrap();
        let conn = open(&cfg).unwrap();
        let byte_size: i64 = conn
            .query_row(
                "SELECT byte_size FROM recall WHERE hash = ?1",
                params![stored.hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            byte_size,
            content.len() as i64,
            "byte_size must keep the true original size for --list to surface"
        );
    }

    #[test]
    fn test_tiny_cap_still_yields_a_recallable_hidden_line() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entry_bytes: 40,
            ..temp_cfg(dir.path())
        };
        let content: Vec<u8> = (0..100)
            .flat_map(|i| format!("line {i:03} padding\n").into_bytes())
            .collect();
        let stored = store_inner(&cfg, &content, "cmd", None, 50).unwrap();
        assert!(
            stored.hidden_lines > 0,
            "even a tiny cap keeps hidden content, so callers never see a None hint"
        );
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        let delta = slice_from_line(&decode(&row).unwrap(), row.shown_upto).to_vec();
        assert_eq!(count_lines(&delta), stored.hidden_lines);
    }

    #[test]
    fn test_truncation_cuts_at_line_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entry_bytes: 12,
            ..temp_cfg(dir.path())
        };
        let stored = store_inner(&cfg, b"aaaa\nbbbb\ncccc\n", "cmd", Some(0), 1).unwrap();
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        assert!(row.truncated);
        assert_eq!(decode(&row).unwrap(), b"aaaa\nbbbb\n");
    }

    #[test]
    fn test_truncation_single_giant_line_falls_back_to_byte_cut() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entry_bytes: 10,
            ..temp_cfg(dir.path())
        };
        let big = vec![b'a'; 100];
        let stored = store_inner(&cfg, &big, "big", Some(0), 1).unwrap();
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        assert!(row.truncated);
        assert_eq!(decode(&row).unwrap().len(), 10);
    }

    #[test]
    fn test_read_paths_never_create_the_db() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let db = dir.path().join("recall_test.db");
        let stats = stats_snapshot_with(&cfg).expect("snapshot on missing db");
        assert!(stats.is_empty());
        assert!(
            !db.exists(),
            "reading stats must never create the database file"
        );
    }

    #[test]
    fn test_stored_hash_always_resolves_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = RetrieverConfig {
            max_entries: 10,
            retention_days: 0,
            ..temp_cfg(dir.path())
        };
        for i in 0..6 {
            store_inner(&cfg, format!("o{i}\n").as_bytes(), "cmd", Some(1), 1).unwrap();
        }
        cfg.max_entries = 3;
        let stored = store_inner(&cfg, b"o0\n", "cmd", Some(1), 1).expect("re-store");
        let conn = open(&cfg).unwrap();
        assert!(
            load_by_hash(&conn, &stored.hash).unwrap().is_some(),
            "a hash returned by store() must resolve immediately"
        );
    }

    #[test]
    fn test_refreshed_entry_outlives_stale_ones() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entries: 5,
            retention_days: 0,
            ..temp_cfg(dir.path())
        };
        let old = store_inner(&cfg, b"first\n", "cmd", Some(1), 1).unwrap();
        for i in 1..5 {
            store_inner(&cfg, format!("mid{i}\n").as_bytes(), "cmd", Some(1), 1).unwrap();
        }
        let conn = open(&cfg).unwrap();
        conn.execute(
            "UPDATE recall SET created_at = created_at - 100 WHERE hash != ?1",
            params![old.hash],
        )
        .unwrap();
        conn.execute(
            "UPDATE recall SET created_at = created_at + 50 WHERE hash = ?1",
            params![old.hash],
        )
        .unwrap();
        drop(conn);
        store_inner(&cfg, b"newest\n", "cmd", Some(1), 1).unwrap();
        let conn = open(&cfg).unwrap();
        assert!(
            load_by_hash(&conn, &old.hash).unwrap().is_some(),
            "a refreshed (recent created_at) entry must not be evicted before stale ones"
        );
    }

    #[test]
    fn test_eviction_same_second_keeps_newest_insertions() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entries: 2,
            retention_days: 0,
            ..temp_cfg(dir.path())
        };
        let conn = open(&cfg).unwrap();
        insert_row(&conn, "zzz999999999", "old1");
        insert_row(&conn, "yyy888888888", "old2");
        insert_row(&conn, "aaa111111111", "newest");
        evict(&conn, &cfg, "aaa111111111");
        let newest: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recall WHERE hash = 'aaa111111111'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            newest, 1,
            "the just-inserted row must survive same-second eviction ties"
        );
    }

    #[test]
    fn test_fifo_count_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entries: 3,
            retention_days: 0,
            ..temp_cfg(dir.path())
        };
        for i in 0..5 {
            let content = format!("output-{i}");
            store_inner(&cfg, content.as_bytes(), &format!("cmd{i}"), Some(0), 1).unwrap();
        }
        let conn = open(&cfg).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM recall", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 3, "FIFO cap should retain only max_entries");
    }

    #[test]
    fn test_dedup_same_content_same_hash() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let a = store_inner(&cfg, b"same output\n", "cmd", Some(0), 1).unwrap();
        let b = store_inner(&cfg, b"same output\n", "cmd", Some(0), 1).unwrap();
        assert_eq!(a.hash, b.hash);
        let conn = open(&cfg).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM recall", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "identical output must dedupe to one row");
    }

    #[test]
    fn test_stats_elision_counted_on_store() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        store_inner(&cfg, b"out1\n", "cargo-test", Some(1), 1).unwrap();
        store_inner(&cfg, b"out2\n", "cargo-test", Some(1), 1).unwrap();
        let stats = stats_snapshot_with(&cfg).unwrap();
        let row = stats
            .iter()
            .find(|s| s.slug == "cargo-test" && s.mode == "sqlite")
            .expect("stat row");
        assert_eq!(row.elisions, 2);
        assert_eq!(row.recalls, 0);
    }

    #[test]
    fn test_stats_modes_never_merge() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let conn = open(&cfg).unwrap();
        bump_stat(&conn, "docker-images", "sqlite", "elisions");
        bump_stat(&conn, "docker-images", "tee", "elisions");
        bump_stat(&conn, "docker-images", "tee", "recalls");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let sqlite = stats
            .iter()
            .find(|s| s.slug == "docker-images" && s.mode == "sqlite")
            .expect("sqlite row");
        let tee = stats
            .iter()
            .find(|s| s.slug == "docker-images" && s.mode == "tee")
            .expect("tee row");
        assert_eq!((sqlite.elisions, sqlite.recalls), (1, 0));
        assert_eq!((tee.elisions, tee.recalls), (1, 1));
    }

    #[test]
    fn test_stats_recall_deduped_per_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"x\ny\n", "vitest", Some(1), 1).unwrap();
        let conn = open(&cfg).unwrap();
        mark_recalled(&conn, &stored.hash, "vitest");
        mark_recalled(&conn, &stored.hash, "vitest");
        mark_recalled(&conn, &stored.hash, "vitest");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let s = stats
            .iter()
            .find(|s| s.slug == "vitest" && s.mode == "sqlite")
            .expect("row");
        assert_eq!(
            (s.elisions, s.recalls),
            (1, 1),
            "re-reading the same entry must not inflate the rate"
        );
    }

    #[test]
    fn test_record_tee_recall_respects_kill_switch() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            record_tee_recall_with(&cfg, "grep", "/tee/1_grep.log");
        });
        assert!(
            !dir.path().join("recall_test.db").exists(),
            "RTK_RECALL=0 must prevent any recall.db write from the hook path"
        );
        let disabled = RetrieverConfig {
            mode: RecoveryMode::Disabled,
            ..temp_cfg(dir.path())
        };
        record_tee_recall_with(&disabled, "grep", "/tee/1_grep.log");
        assert!(!dir.path().join("recall_test.db").exists());
    }

    #[test]
    fn test_tee_recall_deduped_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let conn = open(&cfg).unwrap();
        record_tee_recall_on(&conn, "docker-images", "/tee/1_docker-images.log");
        record_tee_recall_on(&conn, "docker-images", "/tee/1_docker-images.log");
        record_tee_recall_on(&conn, "docker-images", "/tee/2_docker-images.log");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let s = stats
            .iter()
            .find(|s| s.slug == "docker-images" && s.mode == "tee")
            .expect("row");
        assert_eq!(s.recalls, 2, "one count per distinct tee file");
    }

    #[test]
    fn test_force_path_stores_null_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"trimmed list\n", "docker-images", None, 2).unwrap();
        let conn = open(&cfg).unwrap();
        let exit: Option<i64> = conn
            .query_row(
                "SELECT exit_code FROM recall WHERE hash = ?1",
                params![stored.hash],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            exit, None,
            "unknown exit codes must be stored as NULL, not 0"
        );
    }

    #[test]
    fn test_identical_restore_preserves_recalled_flag() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"same fail\n", "cargo_test", Some(1), 1).unwrap();
        let conn = open(&cfg).unwrap();
        mark_recalled(&conn, &stored.hash, "cargo_test");
        store_inner(&cfg, b"same fail\n", "cargo_test", Some(1), 1).unwrap();
        mark_recalled(&conn, &stored.hash, "cargo_test");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let s = stats
            .iter()
            .find(|s| s.slug == "cargo_test" && s.mode == "sqlite")
            .expect("row");
        assert_eq!(
            s.recalls, 1,
            "identical re-store must not reset recalled and re-count reads"
        );
    }

    #[test]
    fn test_stats_recall_counted_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"a\nb\nc\n", "gh-prs", Some(0), 2).unwrap();
        let conn = open(&cfg).unwrap();
        let row = load_by_hash(&conn, &stored.hash).unwrap().unwrap();
        bump_stat(&conn, &row.command, "sqlite", "recalls");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let s = stats
            .iter()
            .find(|s| s.slug == "gh-prs" && s.mode == "sqlite")
            .expect("row");
        assert_eq!((s.elisions, s.recalls), (1, 1));
    }

    #[test]
    fn test_stats_survive_entry_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RetrieverConfig {
            max_entries: 1,
            retention_days: 0,
            ..temp_cfg(dir.path())
        };
        for i in 0..4 {
            store_inner(&cfg, format!("o{i}\n").as_bytes(), "find", Some(1), 1).unwrap();
        }
        let conn = open(&cfg).unwrap();
        let entries: i64 = conn
            .query_row("SELECT COUNT(*) FROM recall", [], |r| r.get(0))
            .unwrap();
        assert_eq!(entries, 1);
        let stats = stats_snapshot_with(&cfg).unwrap();
        let s = stats
            .iter()
            .find(|s| s.slug == "find" && s.mode == "sqlite")
            .expect("row");
        assert_eq!(s.elisions, 4, "stats must survive FIFO eviction");
    }

    #[test]
    fn test_old_schema_db_gains_recalled_column() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE recall (
                hash TEXT PRIMARY KEY, command TEXT NOT NULL, cwd TEXT,
                exit_code INTEGER, created_at INTEGER NOT NULL,
                total_lines INTEGER NOT NULL, shown_upto INTEGER NOT NULL,
                byte_size INTEGER NOT NULL, truncated INTEGER NOT NULL,
                codec TEXT NOT NULL, blob BLOB NOT NULL
            );",
        )
        .unwrap();
        drop(conn);

        let stored =
            store_inner(&cfg, b"x\ny\n", "vitest", Some(1), 1).expect("store on old schema");
        let conn = open(&cfg).unwrap();
        mark_recalled(&conn, &stored.hash, "vitest");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let s = stats
            .iter()
            .find(|s| s.slug == "vitest" && s.mode == "sqlite")
            .expect("row");
        assert_eq!(s.recalls, 1, "recalled column must be added to old DBs");
    }

    /// The path the per-thread connection is cached for.
    fn cached_path() -> Option<PathBuf> {
        CONN_CACHE.with(|cache| cache.borrow().as_ref().map(|(path, _, _)| path.clone()))
    }

    /// A connection to a store that exists, as the readers take it.
    fn open_existing(cfg: &RetrieverConfig) -> Result<Option<Connection>> {
        Ok(open_existing_path(&db_path(cfg)?)?.map(|opened| opened.conn))
    }

    /// A current store missing a table, which only a step can bring back.
    fn store_without_tee_reads(cfg: &RetrieverConfig) {
        open(cfg)
            .expect("a new store should open")
            .execute("DROP TABLE tee_reads", [])
            .expect("drop should succeed");
    }

    /// A recall database as every release before `RecallSchema` left it: the
    /// tables without `recall.recalled`, `user_version` 0, and one stored row.
    fn seed_unversioned_db(path: &std::path::Path) {
        Connection::open(path)
            .expect("open should succeed")
            .execute_batch(
                "CREATE TABLE recall (
                    hash        TEXT PRIMARY KEY,
                    command     TEXT NOT NULL,
                    cwd         TEXT,
                    exit_code   INTEGER,
                    created_at  INTEGER NOT NULL,
                    total_lines INTEGER NOT NULL,
                    shown_upto  INTEGER NOT NULL,
                    byte_size   INTEGER NOT NULL,
                    truncated   INTEGER NOT NULL,
                    codec       TEXT NOT NULL,
                    blob        BLOB NOT NULL
                );
                CREATE TABLE tee_reads (path TEXT PRIMARY KEY);
                CREATE INDEX idx_recall_command ON recall(command, created_at DESC);
                CREATE INDEX idx_recall_created ON recall(created_at);
                CREATE TABLE recall_stats (
                    slug     TEXT NOT NULL,
                    mode     TEXT NOT NULL,
                    elisions INTEGER NOT NULL DEFAULT 0,
                    recalls  INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (slug, mode)
                );
                INSERT INTO recall (hash, command, created_at, total_lines, shown_upto, byte_size, truncated, codec, blob)
                VALUES ('abc', 'vitest', 1, 2, 2, 4, 0, 'raw', x'780a790a');",
            )
            .expect("unversioned schema should seed");
    }

    #[test]
    fn test_fresh_recall_db_is_stamped_current_with_all_tables() {
        let dir = crate::core::test_isolation::tempdir();
        let conn = open(&temp_cfg(dir.path())).expect("a new store should open");

        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        assert_eq!(application_id(&conn), DbKind::Recall.application_id());
        for table in ["recall", "tee_reads", "recall_stats"] {
            assert!(db::table_exists(&conn, table), "{table} should exist");
        }
        assert!(db::column_exists(&conn, "recall", "recalled").expect("columns are readable"));
    }

    #[test]
    fn test_unversioned_recall_db_upgrades_and_keeps_its_row() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        seed_unversioned_db(&path);

        let conn = open_existing(&cfg)
            .expect("the upgrade should succeed")
            .expect("an existing database opens");
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        assert_eq!(
            application_id(&conn),
            DbKind::Recall.application_id(),
            "the upgrade tags it"
        );
        let (command, recalled): (String, i64) = conn
            .query_row("SELECT command, recalled FROM recall", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("the stored row should survive with the new column");
        assert_eq!((command.as_str(), recalled), ("vitest", 0));
    }

    #[test]
    fn test_migrate_recalled_reports_a_refused_alter() {
        let dir = crate::core::test_isolation::tempdir();
        let path = dir.path().join("recall_test.db");
        seed_unversioned_db(&path);

        let conn = Connection::open(&path).expect("open should succeed");
        conn.execute_batch("PRAGMA query_only = ON;")
            .expect("pragma should be set");
        let err = migrate_recalled(&conn).expect_err("the refused ALTER should fail the step");
        assert!(
            format!("{err:#}").contains("add column recall.recalled"),
            "error should name the statement: {err:#}"
        );
    }

    /// A connection to a store the first step reached.
    fn store_at_first_step(path: &std::path::Path) -> Connection {
        seed_unversioned_db(path);
        let conn = Connection::open(path).expect("open should succeed");
        db::apply_migrations(
            &conn,
            &Schema {
                steps: &MIGRATIONS[..1],
                ..SCHEMA
            },
            MigrationMode::GatedByVersion,
        )
        .expect("the Initial step should apply");
        conn
    }

    #[test]
    fn test_failed_recalled_step_keeps_the_previous_stamp_and_is_retried() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        let conn = store_at_first_step(&path);
        // A view cannot take a new column, so the Recalled step fails.
        conn.execute_batch("DROP TABLE recall; CREATE VIEW recall AS SELECT 'abc' AS hash;")
            .expect("view should replace the table");

        let opened = open_existing_path(&path)
            .expect("the failing step should not fail the open")
            .expect("database exists");
        assert!(opened.behind.is_some());
        assert_eq!(user_version(&conn), RecallSchema::Initial as i64);

        conn.execute_batch("DROP VIEW recall; CREATE TABLE recall (hash TEXT PRIMARY KEY);")
            .expect("table should replace the view");
        let reopened = open_existing(&cfg)
            .expect("the retry should succeed")
            .expect("database exists");
        assert!(db::column_exists(&reopened, "recall", "recalled").expect("columns are readable"));
        assert_eq!(user_version(&reopened), SCHEMA_VERSION);
    }

    #[test]
    fn test_current_recall_db_is_not_migrated_again() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        store_without_tee_reads(&cfg);

        let conn = open_existing(&cfg)
            .expect("reopen should succeed")
            .expect("database exists");
        assert!(
            !db::table_exists(&conn, "tee_reads"),
            "a stamped database applies no step again"
        );
    }

    #[test]
    fn test_tee_paths_use_the_cached_connection_and_never_create_the_store() {
        let cached_for = |path: &std::path::Path| cached_path().as_deref() == Some(path);
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");

        record_tee_elision(&cfg, "vitest");
        record_tee_recall_with(&cfg, "vitest", "/tmp/vitest.log");
        assert!(!path.exists(), "the tee path must not create the store");
        assert!(!cached_for(&path));

        drop(open(&cfg).expect("a new store should open"));
        record_tee_elision(&cfg, "vitest");
        assert!(
            cached_for(&path),
            "an elision should use the cached connection"
        );
        CONN_CACHE.with(|cache| *cache.borrow_mut() = None);
        record_tee_recall_with(&cfg, "vitest", "/tmp/vitest.log");
        assert!(
            cached_for(&path),
            "a tee read should use the cached connection"
        );

        let stats = stats_snapshot_with(&cfg).expect("snapshot should succeed");
        let tee = stats
            .iter()
            .find(|s| s.slug == "vitest" && s.mode == "tee")
            .expect("the tee calls should be counted");
        assert_eq!((tee.elisions, tee.recalls), (1, 1));
    }

    /// The recall and tracking schemas on one file: `Tracker::new` and
    /// `ensure_schema_fresh` run under `RTK_DB_PATH`.
    fn tracker_error(path: &std::path::Path) -> anyhow::Error {
        user_env::with_path("RTK_DB_PATH", Some(path), || {
            match (
                tracking::Tracker::new().map(|_| ()),
                tracking::ensure_schema_fresh(),
            ) {
                (Err(gated), Err(always)) => {
                    assert_eq!(format!("{gated:#}"), format!("{always:#}"));
                    gated
                }
                (gated, always) => panic!("both modes should refuse: {gated:?} {always:?}"),
            }
        })
    }

    #[test]
    fn test_the_cache_does_not_serve_another_path() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let other = RetrieverConfig {
            database_path: Some(dir.path().join("other.db")),
            ..RetrieverConfig::default()
        };
        with_open(&cfg, |_| Ok(())).expect("a new store should open");
        drop(open(&other).expect("a second store should open"));

        let served = with_existing(&other, |conn| Ok(conn.path().map(str::to_owned)))
            .expect("the second store should open")
            .expect("the second store exists");
        // SQLite reports the path with symlinks resolved (`/var` is `/private/var`
        // on macOS), so both sides are.
        let canonical = |path: &std::path::Path| {
            std::fs::canonicalize(path).expect("the store's path should resolve")
        };
        assert_eq!(
            canonical(std::path::Path::new(
                served.as_deref().expect("the connection has a path")
            )),
            canonical(&db_path(&other).expect("path resolves")),
            "another path does not get this path's connection"
        );
        assert_eq!(cached_path(), Some(db_path(&other).expect("path resolves")));
    }

    /// Windows cannot delete a file SQLite has open, so a connection can never
    /// outlive its file there and the cache has nothing to guard against.
    #[test]
    #[cfg(unix)]
    fn test_the_cache_does_not_serve_a_removed_store() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        with_open(&cfg, |_| Ok(())).expect("a new store should open");
        std::fs::remove_file(db_path(&cfg).expect("path resolves"))
            .expect("the store should be removed");

        assert!(
            with_existing(&cfg, |_| Ok(()))
                .expect("a missing store is not an error")
                .is_none(),
            "a removed store is not served from the cache"
        );
        assert_eq!(cached_path(), None, "the stale connection is dropped");
    }

    #[test]
    #[cfg(unix)]
    fn test_the_cache_does_not_serve_a_store_deleted_and_recreated() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        with_open(&cfg, |_| Ok(())).expect("a new store should open");
        std::fs::remove_file(&path).expect("the store should be removed");
        // A new file at the same path, with a row the old, unlinked one lacks.
        let fresh = open(&cfg).expect("a new store should open");
        bump_stat(&fresh, "vitest", "tee", "elisions");

        let rows = with_existing(&cfg, |conn| {
            Ok(
                conn.query_row("SELECT COUNT(*) FROM recall_stats", [], |row| {
                    row.get::<_, i64>(0)
                })?,
            )
        })
        .expect("the recreated store should open")
        .expect("the recreated store exists");
        assert_eq!(rows, 1, "the connection is to the new file");
    }

    #[test]
    #[cfg(unix)]
    fn test_a_store_replaced_while_it_opens_is_used_once_and_not_cached() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        drop(open(&cfg).expect("a new store should open"));

        // The store is deleted and recreated after the open, before the cache
        // looks at the path again.
        let opened = with_cached(
            path.clone(),
            |p| {
                let conn = open_existing_path(p)?;
                std::fs::remove_file(p).expect("the store should be removed");
                drop(open_path(p)?);
                Ok(conn)
            },
            |_| Ok(()),
        )
        .expect("the open should succeed");

        assert!(opened.is_some(), "the connection is still used once");
        assert_eq!(cached_path(), None, "but it is not cached for the new file");
    }

    /// `path` as a failed step leaves it: readable, with the step not applied.
    fn behind(path: &Path) -> Opened {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("the store should open read-only");
        Opened {
            conn,
            behind: Some("disk full".to_string()),
        }
    }

    /// A statement on a column no store has.
    fn delete_by_missing_column(conn: &Connection) -> Result<()> {
        conn.execute("DELETE FROM recall WHERE no_such_column = 1", [])?;
        Ok(())
    }

    /// What [`delete_by_missing_column`] fails with on a store behind.
    const MISSING_COLUMN_NOTED: &str =
        "no such column: no_such_column (recall database was not upgraded: disk full)";

    /// A store the first step reached, whose `recalled` step cannot run.
    fn stuck_store(cfg: &RetrieverConfig) -> PathBuf {
        let path = db_path(cfg).expect("path resolves");
        let conn = store_at_first_step(&path);
        conn.execute_batch("DROP TABLE recall; CREATE VIEW recall AS SELECT 'abc' AS hash;")
            .expect("view should replace the table");
        path
    }

    #[test]
    fn test_a_store_that_failed_to_upgrade_says_why() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        stuck_store(&cfg);

        let note = not_upgraded_with(&cfg).expect("the store is behind");
        assert!(
            note.starts_with("recall database was not upgraded: "),
            "{note}"
        );
    }

    #[test]
    fn test_a_current_or_missing_store_has_nothing_to_say() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        assert_eq!(not_upgraded_with(&cfg), None, "no store");
        let path = db_path(&cfg).expect("path resolves");
        assert!(!path.exists(), "and none is created");

        drop(open_path(&path).expect("the store should be created"));
        assert_eq!(not_upgraded_with(&cfg), None, "a current store");
    }

    #[test]
    fn test_a_reset_gives_the_migration_of_the_store_another_chance() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        // A store at its first version, without the column the reset clears, that the
        // cached connection found stuck.
        let conn = store_at_first_step(&path);
        with_cached(
            path.clone(),
            |_| {
                Ok(Some(Opened {
                    conn,
                    behind: Some("database is locked".to_string()),
                }))
            },
            |_| Ok(()),
        )
        .expect("the connection should be cached");

        reset_stats_with(&cfg).expect("the column should be back");
        assert_eq!(
            not_upgraded_with(&cfg),
            None,
            "and it is not behind anymore"
        );

        let reopened = Connection::open(&path).expect("open should succeed");
        assert!(db::column_exists(&reopened, "recall", "recalled").expect("columns are readable"));
    }

    #[test]
    fn test_a_store_behind_serves_what_it_holds() {
        let dir = crate::core::test_isolation::tempdir();
        let path = dir.path().join("recall_test.db");
        seed_unversioned_db(&path);

        let command = with_cached(
            path.clone(),
            |p| Ok(Some(behind(p))),
            |conn| Ok(conn.query_row("SELECT command FROM recall", [], |r| r.get::<_, String>(0))?),
        )
        .expect("what the store holds should be read")
        .expect("the store should be there");

        assert_eq!(command, "vitest");
    }

    #[test]
    fn test_a_store_behind_says_why_a_column_is_missing() {
        let dir = crate::core::test_isolation::tempdir();
        let path = dir.path().join("recall_test.db");
        seed_unversioned_db(&path);

        let first = with_cached(
            path.clone(),
            |p| Ok(Some(behind(p))),
            delete_by_missing_column,
        )
        .expect_err("the column is missing");
        // The same connection, now served from the cache.
        let cached = with_cached(
            path.clone(),
            |_| panic!("the connection should be cached"),
            delete_by_missing_column,
        )
        .expect_err("the column is still missing");
        for err in [first, cached] {
            assert_eq!(format!("{err:#}"), MISSING_COLUMN_NOTED);
        }
    }

    /// A connection used once and not cached: its file went away after the open.
    #[cfg(unix)]
    #[test]
    fn test_a_store_behind_says_why_on_a_connection_that_is_not_cached() {
        let dir = crate::core::test_isolation::tempdir();
        let path = dir.path().join("recall_test.db");
        seed_unversioned_db(&path);

        let err = with_cached(
            path,
            |p| {
                let opened = behind(p);
                std::fs::remove_file(p).expect("the store should be removed");
                Ok(Some(opened))
            },
            delete_by_missing_column,
        )
        .expect_err("the column is missing");

        assert_eq!(format!("{err:#}"), MISSING_COLUMN_NOTED);
    }

    #[test]
    fn test_only_a_missing_table_on_a_store_behind_gets_the_note() {
        let dir = crate::core::test_isolation::tempdir();
        let path = dir.path().join("recall_test.db");
        seed_unversioned_db(&path);
        let missing = |conn: &Connection| -> Result<()> {
            conn.execute("DELETE FROM no_such_table", [])?;
            Ok(())
        };

        let current = Opened {
            conn: Connection::open(&path).expect("open should succeed"),
            behind: None,
        };
        let err = query(&current, missing).expect_err("the table is missing");
        assert_eq!(
            db::missing_object(&err),
            Some("no such table: no_such_table"),
            "the error is left as it is"
        );

        let err = query(&behind(&path), |_| -> Result<()> {
            anyhow::bail!("the entry is corrupt")
        })
        .expect_err("the query fails");
        assert_eq!(format!("{err:#}"), "the entry is corrupt");
    }

    #[test]
    fn test_init_leaves_the_store_alone_without_a_data_directory() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());

        replay_at(None, &cfg).expect("no data directory means no store, not a failure");
    }

    #[test]
    fn test_init_leaves_the_store_alone_when_the_configuration_cannot_be_loaded() {
        use crate::core::user_dirs;

        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        store_without_tee_reads(&cfg);
        // A broken configuration, which `Config::load` rejects and a default
        // would have read as "recall enabled". The user directories are this
        // test's own, so the file is seen by no other test.
        let outcome = crate::core::test_isolation::with_root(dir.path(), || {
            let config_dir = user_dirs::config().expect("a test build has a config dir");
            std::fs::create_dir_all(&config_dir).expect("config dir should be created");
            std::fs::write(
                config_dir.join("config.toml"),
                "[retriever\nmode = \"disabled\"\n",
            )
            .expect("config should be written");
            user_env::with_path("RTK_RECALL_DB", Some(&path), ensure_schema_fresh)
        });

        let err = outcome.expect_err("an unreadable configuration is reported");
        assert!(
            format!("{err:#}").contains("Failed to load the configuration"),
            "{err:#}"
        );
        let conn = Connection::open(&path).expect("open should succeed");
        assert!(
            !db::table_exists(&conn, "tee_reads"),
            "the store is left alone"
        );
    }

    #[test]
    fn test_init_does_nothing_while_recall_is_disabled() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        store_without_tee_reads(&cfg);
        let table_back = || {
            let conn = Connection::open(&path).expect("open should succeed");
            db::table_exists(&conn, "tee_reads")
        };

        let disabled = RetrieverConfig {
            mode: RecoveryMode::Disabled,
            ..temp_cfg(dir.path())
        };
        ensure_schema_fresh_with(&disabled).expect("a disabled replay is a no-op");
        assert!(!table_back(), "retriever.mode = disabled");
        for variable in ["RTK_RECALL", "RTK_TEE"] {
            user_env::with_vars(&[(variable, Some("0"))], || {
                ensure_schema_fresh_with(&cfg).expect("a disabled replay is a no-op");
            });
            assert!(!table_back(), "{variable}=0");
        }

        ensure_schema_fresh_with(&cfg).expect("an enabled replay works");
        assert!(table_back());
    }

    #[test]
    fn test_readers_share_the_cached_connection_and_never_create_the_store() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        let cached = |path: &std::path::Path| cached_path().as_deref() == Some(path);

        assert!(
            stats_snapshot_with(&cfg)
                .expect("a missing store has no stats")
                .is_empty()
        );
        reset_stats_with(&cfg).expect("a missing store has nothing to reset");
        assert!(!path.exists() && !cached(&path));

        drop(open(&cfg).expect("a new store should open"));
        stats_snapshot_with(&cfg).expect("snapshot should succeed");
        assert!(cached(&path), "a reader should use the cached connection");
    }

    #[test]
    fn test_failed_reset_leaves_the_cached_connection_usable() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        store_without_tee_reads(&cfg);

        let err = reset_stats_with(&cfg).expect_err("the reset needs tee_reads");
        assert!(
            format!("{err:#}").contains("Failed to clear recall stats"),
            "{err:#}"
        );
        let idle = with_existing(&cfg, |conn| Ok(conn.is_autocommit()))
            .expect("the store should open")
            .expect("the store exists");
        assert!(idle, "a failed reset must not leave a transaction open");
        assert!(
            stats_snapshot_with(&cfg).is_ok(),
            "readers still work after the failed reset"
        );
    }

    #[test]
    fn test_tracking_refuses_a_recall_file_and_writes_nothing() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        drop(open(&cfg).expect("a new store should open"));
        let path = db_path(&cfg).expect("path resolves");

        let err = tracker_error(&path);
        assert!(
            format!("{err:#}").contains(
                "is the rtk recall database, not the tracking one; set RTK_DB_PATH or [tracking] database_path to another file"
            ),
            "error should name the database: {err:#}"
        );
        let conn = Connection::open(&path).expect("open should succeed");
        assert_eq!(application_id(&conn), DbKind::Recall.application_id());
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
        assert!(!db::table_exists(&conn, "commands"));
    }

    #[test]
    fn test_recall_refuses_a_tracking_file_and_writes_nothing() {
        let dir = crate::core::test_isolation::tempdir();
        let path = dir.path().join("history.db");
        user_env::with_path("RTK_DB_PATH", Some(&path), || {
            tracking::Tracker::new().expect("a new tracking database should open");
        });
        let cfg = RetrieverConfig {
            database_path: Some(path.clone()),
            ..RetrieverConfig::default()
        };
        let before = {
            let conn = Connection::open(&path).expect("open should succeed");
            (application_id(&conn), user_version(&conn))
        };

        let refusals = [
            open(&cfg).map(|_| ()),
            with_existing(&cfg, |_| Ok(())).map(|_| ()),
            Connection::open(&path)
                .map_err(anyhow::Error::from)
                .and_then(|conn| db::apply_migrations(&conn, &SCHEMA, MigrationMode::Always)),
        ];
        for refusal in refusals {
            let err = refusal.expect_err("a tracking file is not a recall store");
            assert!(
                format!("{err:#}").contains(
                "is the rtk tracking database, not the recall one; set RTK_RECALL_DB or [retriever] database_path to another file"
            ),
                "error should name the database: {err:#}"
            );
        }
        let conn = Connection::open(&path).expect("open should succeed");
        assert_eq!((application_id(&conn), user_version(&conn)), before);
        assert!(!db::table_exists(&conn, "recall"));
    }

    #[test]
    fn test_recall_refuses_an_untagged_file_with_a_stamp() {
        let dir = crate::core::test_isolation::tempdir();
        let path = dir.path().join("history.db");
        user_env::with_path("RTK_DB_PATH", Some(&path), || {
            tracking::Tracker::new().expect("a new tracking database should open");
        });
        // A tracking database from a release that tagged nothing.
        Connection::open(&path)
            .expect("open should succeed")
            .pragma_update(None, "application_id", 0)
            .expect("tag should be cleared");
        let cfg = RetrieverConfig {
            database_path: Some(path.clone()),
            ..RetrieverConfig::default()
        };

        let err = open(&cfg).expect_err("a legacy tracking file is not a recall store");
        assert!(
            format!("{err:#}").contains(
                "is not the recall database (it is an older rtk database or another application's file); set RTK_RECALL_DB or [retriever] database_path to another file"
            ),
            "error should name the database: {err:#}"
        );
        let conn = Connection::open(&path).expect("open should succeed");
        assert_eq!(application_id(&conn), 0);
        assert!(!db::table_exists(&conn, "recall"));
    }

    #[test]
    #[cfg(unix)]
    fn test_open_restricts_the_database_and_its_sidecars() {
        // Both openers meet a file that exists; a store nobody has created is
        // covered by the umask test below.
        for via_open_existing in [false, true] {
            let dir = crate::core::test_isolation::tempdir();
            let cfg = temp_cfg(dir.path());
            let path = db_path(&cfg).expect("path resolves");
            // Held open so the sidecars outlive it.
            let holder = Connection::open(&path).expect("open should succeed");
            db::testing::enable_wal(&holder);
            holder
                .execute("CREATE TABLE held (x INTEGER)", [])
                .expect("table should be created");
            let files: Vec<_> = std::iter::once(path.clone())
                .chain(db::db_sidecars(&path))
                .collect();
            for file in &files {
                db::testing::chmod(file, 0o644);
            }

            if via_open_existing {
                open_existing(&cfg)
                    .expect("the open should succeed")
                    .expect("the store exists");
            } else {
                open(&cfg).expect("the open should succeed");
            }
            for file in &files {
                assert_eq!(
                    db::testing::mode_bits(file),
                    0o600,
                    "expected 0600 on {} (open_existing: {via_open_existing})",
                    file.display()
                );
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn test_a_new_store_and_its_sidecars_are_owner_only_under_umask_022() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");
        assert!(!path.exists(), "this is a store nobody has created");

        // Kept open: the `-wal`/`-shm` this connection created exist only while it does.
        let opened = crate::core::test_isolation::with_umask(0o022, || open(&cfg));

        let _conn = opened.expect("a new store should open");
        let files: Vec<_> = std::iter::once(path.clone())
            .chain(db::db_sidecars(&path))
            .collect();
        for file in &files {
            assert_eq!(
                db::testing::mode_bits(file),
                0o600,
                "expected 0600 on {}",
                file.display()
            );
        }
    }

    /// The existing-store opener on a store restored as `0444`: current, and
    /// unversioned (so it has steps to run).
    #[test]
    #[cfg(unix)]
    fn test_a_read_only_store_is_made_writable_and_written() {
        for unversioned in [false, true] {
            let dir = crate::core::test_isolation::tempdir();
            let cfg = temp_cfg(dir.path());
            let path = db_path(&cfg).expect("path resolves");
            if unversioned {
                seed_unversioned_db(&path);
            } else {
                drop(open(&cfg).expect("a new store should open"));
            }
            db::testing::chmod(&path, 0o444);
            if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
                eprintln!(
                    "skipped (unversioned: {unversioned}): a 0444 store stays writable for this user (root)"
                );
                continue;
            }

            let written = with_existing(&cfg, |conn| {
                conn.execute("INSERT INTO tee_reads (path) VALUES ('/tmp/x.log')", [])?;
                Ok(user_version(conn))
            })
            .expect("a read-only store should open writable")
            .expect("the store exists");
            assert_eq!(written, SCHEMA_VERSION, "unversioned: {unversioned}");
            CONN_CACHE.with(|cache| *cache.borrow_mut() = None);
        }
    }

    #[test]
    fn test_init_replays_the_steps_on_an_existing_store_only() {
        let dir = crate::core::test_isolation::tempdir();
        let cfg = temp_cfg(dir.path());
        let path = db_path(&cfg).expect("path resolves");

        ensure_schema_fresh_with(&cfg).expect("a missing store is not an error");
        assert!(!path.exists(), "rtk init must not create the store");

        store_without_tee_reads(&cfg);
        ensure_schema_fresh_with(&cfg).expect("the replay should succeed");

        let conn = Connection::open(&path).expect("open should succeed");
        assert!(
            db::table_exists(&conn, "tee_reads"),
            "the replay recreates a dropped table"
        );
        assert_eq!(user_version(&conn), SCHEMA_VERSION);
    }

    #[test]
    fn test_stat_key_canonical_across_elision_and_recall_sides() {
        let raw = "helm install a-very-long-release-name ./some/long/chart/path";
        let filename_slug = crate::core::tee_file::sanitize_slug(raw);
        assert_eq!(
            stat_key(raw),
            stat_key(&filename_slug),
            "raw slug and tee-filename slug must map to the same stats key"
        );
    }

    #[test]
    fn test_stat_key_bounds_toml_raw_command_slugs() {
        let a = stat_key("helm install myapp ./chart");
        let b = stat_key("helm install other ./elsewhere --wait");
        assert_eq!(a, b, "same subcommand family must aggregate");
        assert!(a.len() <= 24, "key stays bounded: {a}");
        assert!(a.starts_with("helm"), "key stays readable: {a}");
    }

    #[test]
    fn test_bump_stat_uses_canonical_key() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let conn = open(&cfg).unwrap();
        let raw = "helm install a-very-long-release-name ./some/long/chart/path";
        bump_stat(&conn, raw, "tee", "elisions");
        let filename_slug = crate::core::tee_file::sanitize_slug(raw);
        bump_stat(&conn, &filename_slug, "tee", "recalls");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let rows: Vec<_> = stats.iter().filter(|s| s.mode == "tee").collect();
        assert_eq!(
            rows.len(),
            1,
            "one reconciled row, got: {:?}",
            rows.iter().map(|r| &r.slug).collect::<Vec<_>>()
        );
        assert_eq!((rows[0].elisions, rows[0].recalls), (1, 1));
    }

    #[test]
    fn test_stat_family_collapses_invocation_slugs() {
        assert_eq!(stat_family("grep_0__tmp__tmpXYZ"), "grep");
        assert_eq!(stat_family("grep_9_src_cmds_cloud_wget"), "grep");
        assert_eq!(stat_family("grep_skipped"), "grep_skipped");
        assert_eq!(stat_family("docker-images"), "docker-images");
        assert_eq!(stat_family("aws_s3_ls"), "aws_s3_ls");
        assert_eq!(stat_family("cargo_test"), "cargo_test");
    }

    #[test]
    fn test_stats_snapshot_aggregates_families() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let conn = open(&cfg).unwrap();
        bump_stat(&conn, "grep_0__tmp_a", "sqlite", "elisions");
        bump_stat(&conn, "grep_1__tmp_b", "sqlite", "elisions");
        bump_stat(&conn, "grep_1__tmp_b", "sqlite", "recalls");
        let stats = stats_snapshot_with(&cfg).unwrap();
        let greps: Vec<_> = stats
            .iter()
            .filter(|s| s.mode == "sqlite" && s.slug == "grep")
            .collect();
        assert_eq!(greps.len(), 1, "one aggregated family row");
        assert_eq!((greps[0].elisions, greps[0].recalls), (2, 1));
    }

    fn insert_row(conn: &Connection, hash: &str, command: &str) {
        conn.execute(
            "INSERT INTO recall (hash, command, created_at, total_lines, shown_upto, byte_size, truncated, codec, blob)
             VALUES (?1, ?2, 1, 1, 1, 1, 0, 'raw', x'61')",
            params![hash, command],
        )
        .unwrap();
    }

    #[test]
    fn test_ambiguous_prefix_errors_with_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let conn = open(&cfg).unwrap();
        insert_row(&conn, "aaa111111111", "cmd1");
        insert_row(&conn, "aaa222222222", "cmd2");
        let err = load_by_hash(&conn, "aaa").expect_err("must be ambiguous");
        let msg = err.to_string();
        assert!(msg.contains("aaa111111111"), "candidates listed: {msg}");
        assert!(msg.contains("aaa222222222"), "candidates listed: {msg}");
    }

    #[test]
    fn test_unique_prefix_still_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let conn = open(&cfg).unwrap();
        insert_row(&conn, "aaa111111111", "cmd1");
        insert_row(&conn, "bbb222222222", "cmd2");
        assert!(load_by_hash(&conn, "aaa").unwrap().is_some());
        assert!(load_by_hash(&conn, "aaa111111111").unwrap().is_some());
        assert!(load_by_hash(&conn, "ccc").unwrap().is_none());
    }

    #[test]
    fn test_load_by_hash_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = temp_cfg(dir.path());
        let stored = store_inner(&cfg, b"hello world\n", "cmd", Some(0), 1).unwrap();
        let conn = open(&cfg).unwrap();
        let prefix = &stored.hash[..6];
        assert!(load_by_hash(&conn, prefix).unwrap().is_some());
    }
}
