//! SQLite-based crash-safe index for the two-phase disk cache.
//!
//! Opened in WAL mode with `synchronous=NORMAL` for multi-reader/single-writer
//! safety and crash recovery. The WAL is replayed on next open after a crash.
//!
//! # Schema migrations
//!
//! Migrations are tracked in the `schema_migrations` table keyed by a
//! stable migration id (`m001_initial_schema`, `m002_add_leases_refcount`,
//! ...). On open, every registered migration is applied in order, inside
//! its own transaction, unless it has already been recorded. This lets
//! older production databases (created before a column existed) pick up
//! schema deltas idempotently — adding a new migration is append-only.
//!
//! The legacy `cache_meta.schema_version` key is still written for
//! backwards compatibility with any tooling that inspects it, but the
//! authoritative source of truth is `schema_migrations`.
//!
//! # Module layout
//!
//! This module is split across several files to keep individual files
//! under the workspace LOC gate:
//!
//! - `mod.rs` — core types ([`CacheEntry`], [`CacheIndex`]) plus
//!   `open`/`migrate`/`schema_version` lifecycle.
//! - `queries.rs` — `impl CacheIndex` block with all lookup / mutation /
//!   lease / LRU / reconciliation methods.
//! - `migrations.rs` — append-only migration list and helpers.
//! - `pid.rs` — platform-specific PID liveness check.
//! - `tests.rs` — the index test suite (gated by `#[cfg(test)]`).
//!
//! The public API is unchanged: external callers continue to refer to
//! `super::index::{CacheIndex, CacheEntry}`.

use super::paths::{self, Kind};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

mod migrations;
mod pid;
mod queries;

#[cfg(test)]
mod tests;

use migrations::MIGRATIONS;

/// Legacy version pin written to `cache_meta` for backwards compatibility.
///
/// The real source of truth is the `schema_migrations` table. This value
/// is mirrored so older tools that read `cache_meta.schema_version` keep
/// working.
const LEGACY_SCHEMA_VERSION: i64 = 1;

/// How long a writer waits for a sibling connection's lock before reporting
/// `SQLITE_BUSY` (FastLED/fbuild#2410). SQLite's default busy handler is 0 ms,
/// so every write race on a shared cache root fails the loser immediately; 30 s
/// comfortably covers a peer's single upsert while still bounding a wedged one.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The busy handler does NOT cover the `journal_mode = WAL` upgrade: the pragma
/// needs an exclusive lock and answers `SQLITE_BUSY` without invoking the
/// handler while a sibling holds a transaction (measured, see
/// `test_open_serializes_behind_a_concurrent_writer`). Retry the whole init a
/// bounded number of times instead; 20 x 100 ms outlasts a peer's single upsert
/// long enough for the upgrade to land and never blocks a caller indefinitely.
const BUSY_RETRY_ATTEMPTS: u32 = 20;
const BUSY_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// A row in the `entries` table.
#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub id: i64,
    pub kind: Kind,
    pub url: String,
    pub stem: String,
    pub hash: String,
    pub version: String,
    pub archive_path: Option<String>,
    pub archive_bytes: Option<i64>,
    pub archive_sha256: Option<String>,
    pub installed_path: Option<String>,
    pub installed_bytes: Option<i64>,
    pub installed_at: Option<i64>,
    pub archived_at: Option<i64>,
    pub last_used_at: i64,
    pub use_count: i64,
    pub pinned: i64,
}

/// The crash-safe SQLite index.
///
/// Wraps the connection in a `Mutex` so the index is `Send + Sync`
/// and can be shared via `Arc` across threads.
pub struct CacheIndex {
    pub(super) conn: Mutex<Connection>,
    cache_root: PathBuf,
}

impl CacheIndex {
    /// Open (or create) the index at the standard location under `cache_root`.
    /// Runs migrations if needed.
    ///
    /// If the existing `index.sqlite` is corrupt or not a SQLite database
    /// (`SQLITE_CORRUPT` / `SQLITE_NOTADB` or failing `PRAGMA quick_check`),
    /// the broken file is quarantined to `index.sqlite.corrupt.<epoch>`,
    /// stale `-wal`/`-shm` sidecars are removed, and a fresh index is
    /// initialized automatically.
    pub fn open(cache_root: &Path) -> rusqlite::Result<Self> {
        std::fs::create_dir_all(cache_root).map_err(|e| {
            rusqlite::Error::InvalidPath(PathBuf::from(format!(
                "failed to create cache root: {}",
                e
            )))
        })?;

        match Self::open_and_init_retrying_busy(cache_root) {
            Ok(idx) => Ok(idx),
            Err(err) if Self::is_corruption_error(&err) => {
                match Self::quarantine_corrupt_index(cache_root) {
                    Ok(Some(quarantined)) => {
                        tracing::warn!(
                            "disk_cache: corrupt SQLite index detected ({err}); \
                             quarantined to {} and reinitializing fresh index",
                            quarantined.display()
                        );
                    }
                    Ok(None) => {
                        tracing::warn!(
                            "disk_cache: corrupt SQLite index detected ({err}); \
                             cleaned sidecars and reinitializing fresh index"
                        );
                    }
                    Err(io_err) => {
                        tracing::warn!(
                            "disk_cache: corrupt SQLite index detected ({err}), \
                             but failed to quarantine {}: {io_err}",
                            paths::index_path(cache_root).display()
                        );
                        return Err(err);
                    }
                }
                Self::open_and_init_retrying_busy(cache_root)
            }
            Err(err) => Err(err),
        }
    }

    /// Open and initialize, retrying while a sibling connection holds the lock.
    ///
    /// `busy_timeout` serializes individual statements, but the `journal_mode`
    /// upgrade bypasses the busy handler and reports `SQLITE_BUSY` straight to
    /// the caller, which a shared cache root hits routinely
    /// (FastLED/fbuild#2410). A retry keeps the loser of that race out of the
    /// "cache is broken" path.
    fn open_and_init_retrying_busy(cache_root: &Path) -> rusqlite::Result<Self> {
        let mut attempt: u32 = 0;
        loop {
            match Self::open_and_init(cache_root) {
                Err(error) if Self::is_busy_error(&error) && attempt < BUSY_RETRY_ATTEMPTS => {
                    attempt += 1;
                    tracing::debug!(
                        "disk_cache: index open lost a lock race ({error}); retry {}/{} after {:?}",
                        attempt,
                        BUSY_RETRY_ATTEMPTS,
                        BUSY_RETRY_BACKOFF
                    );
                    fbuild_core::time::sleep_blocking(BUSY_RETRY_BACKOFF);
                }
                other => return other,
            }
        }
    }

    fn is_busy_error(err: &rusqlite::Error) -> bool {
        matches!(
            err,
            rusqlite::Error::SqliteFailure(sqlite_err, _)
                if matches!(
                    sqlite_err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the one guarded open: busy_timeout is set before the WAL switch and the migrations run"
    )]
    fn open_and_init(cache_root: &Path) -> rusqlite::Result<Self> {
        let db_path = paths::index_path(cache_root);
        let conn = Connection::open(&db_path)?;

        // Serialize concurrent writers instead of failing them: several CI
        // slots can share one cache root on a pooled runner (FastLED/fbuild#2410),
        // and SQLite's default busy handler is 0 ms, which reports SQLITE_BUSY
        // to the loser of any write race.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // WAL mode for crash safety and concurrent access
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Enable foreign keys
        conn.pragma_update(None, "foreign_keys", "ON")?;

        Self::verify_integrity(&conn)?;

        let idx = Self {
            conn: Mutex::new(conn),
            cache_root: cache_root.to_path_buf(),
        };
        idx.migrate()?;
        Ok(idx)
    }

    /// Run a fast structural integrity probe so silent B-tree page corruption
    /// is caught on open rather than surfacing later during builds or GC.
    fn verify_integrity(conn: &Connection) -> rusqlite::Result<()> {
        let status: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        if status.eq_ignore_ascii_case("ok") {
            Ok(())
        } else {
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some(format!("PRAGMA quick_check failed: {status}")),
            ))
        }
    }

    fn is_corruption_error(err: &rusqlite::Error) -> bool {
        matches!(
            err,
            rusqlite::Error::SqliteFailure(sqlite_err, _)
                if matches!(
                    sqlite_err.code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                )
        )
    }

    /// Move a broken `index.sqlite` aside to `index.sqlite.corrupt.<epoch>`
    /// (preserving it for forensics) and delete stale `-wal`/`-shm` sidecars.
    fn quarantine_corrupt_index(cache_root: &Path) -> std::io::Result<Option<PathBuf>> {
        let db_path = paths::index_path(cache_root);
        let target = Self::next_corrupt_quarantine_path(cache_root);

        let quarantined = match std::fs::rename(&db_path, &target) {
            Ok(()) => Some(target),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };

        for sidecar in [
            paths::index_wal_path(cache_root),
            paths::index_shm_path(cache_root),
        ] {
            if let Err(err) = std::fs::remove_file(&sidecar) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        "disk_cache: failed to remove stale SQLite sidecar {}: {err}",
                        sidecar.display()
                    );
                }
            }
        }

        Ok(quarantined)
    }

    fn next_corrupt_quarantine_path(cache_root: &Path) -> PathBuf {
        let epoch = Self::now_epoch();
        let base = paths::index_corrupt_path(cache_root, epoch, None);
        if !base.exists() {
            return base;
        }
        for suffix in 1..u32::MAX {
            let candidate = paths::index_corrupt_path(cache_root, epoch, Some(suffix));
            if !candidate.exists() {
                return candidate;
            }
        }
        base
    }

    /// Open with an in-memory database (for testing).
    #[cfg(test)]
    pub fn open_in_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let idx = Self {
            conn: Mutex::new(conn),
            cache_root: PathBuf::from("/tmp/test_cache"),
        };
        idx.migrate()?;
        Ok(idx)
    }

    fn migrate(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        Self::run_migrations(&conn)
    }

    /// Bootstrap the migrations-tracking table and run each registered
    /// migration exactly once. Safe to call against fresh *or* pre-existing
    /// databases; each migration is wrapped in its own transaction.
    fn run_migrations(conn: &Connection) -> rusqlite::Result<()> {
        // Bootstrap the migrations-tracking table. We can't use the
        // migration framework itself for this because it's what records
        // whether a migration ran.
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                id         TEXT PRIMARY KEY,
                applied_at INTEGER NOT NULL
            );",
        )?;

        for m in MIGRATIONS {
            let already_applied: bool = conn
                .query_row(
                    "SELECT 1 FROM schema_migrations WHERE id = ?1",
                    params![m.id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if already_applied {
                continue;
            }

            let tx = conn.unchecked_transaction()?;
            (m.up)(&tx)?;
            tx.execute(
                "INSERT INTO schema_migrations (id, applied_at) VALUES (?1, ?2)",
                params![m.id, Self::now_epoch()],
            )?;
            tx.commit()?;
        }

        // Mirror the legacy cache_meta.schema_version key so any tooling
        // that inspects it sees the expected value. Best-effort — the
        // authoritative source is now `schema_migrations`.
        let _ = conn.execute(
            "INSERT OR REPLACE INTO cache_meta (key, value) VALUES ('schema_version', ?1)",
            params![LEGACY_SCHEMA_VERSION.to_string()],
        );

        Ok(())
    }

    /// Get the current schema version.
    pub fn schema_version(&self) -> rusqlite::Result<i64> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT value FROM cache_meta WHERE key = 'schema_version'",
            [],
            |row| {
                let v: String = row.get(0)?;
                Ok(v.parse::<i64>().unwrap_or(0))
            },
        )
        .optional()
        .map(|opt| opt.unwrap_or(0))
    }

    pub(super) fn now_epoch() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
    }

    /// Get a reference to the cache root path.
    pub fn cache_root(&self) -> &Path {
        &self.cache_root
    }
}
