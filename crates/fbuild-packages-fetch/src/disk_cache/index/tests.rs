//! Tests for the SQLite cache index.

use rusqlite::{Connection, OptionalExtension, params};

use super::super::paths::{self, Kind};
use super::CacheIndex;
use super::migrations::{MIGRATIONS, leases_has_refcount};

#[test]
fn test_index_open_creates_schema() {
    let tmp = tempfile::TempDir::new().unwrap();
    let idx = CacheIndex::open(tmp.path()).unwrap();
    assert_eq!(idx.schema_version().unwrap(), 1);
    assert_eq!(idx.entry_count().unwrap(), 0);
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "raw connection: the test holds a write transaction to prove the guarded open waits"
)]
fn test_open_serializes_behind_a_concurrent_writer() {
    // Two CI slots can share one cache root (FastLED/fbuild#2410). Opening the
    // index switches the journal to WAL and then migrates the schema, and both
    // need a file lock: with SQLite's default 0 ms busy handler the loser of
    // that race reports SQLITE_BUSY and the whole cache reads as broken. The
    // 30 s busy_timeout set before either step is what covers them, so this
    // test holds a write transaction across both and expects the open to wait
    // for it rather than fail.
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = paths::index_path(tmp.path());
    let release = std::sync::Arc::new(std::sync::Barrier::new(2));
    let holding = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let writer = std::thread::spawn({
        let release = release.clone();
        let holding = holding.clone();
        move || {
            let conn = Connection::open(&db_path).expect("raw writer connection");
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS busy_probe (id INTEGER);
                 BEGIN IMMEDIATE;
                 INSERT INTO busy_probe VALUES (1);",
            )
            .expect("write transaction");
            release.wait();
            std::thread::sleep(std::time::Duration::from_millis(400));
            conn.execute_batch("COMMIT;").expect("commit");
            holding.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    });
    release.wait();
    // The writer is inside BEGIN IMMEDIATE by now; a 0 ms busy handler would
    // answer Busy immediately here.
    let idx = CacheIndex::open(tmp.path()).expect("open must wait, not report SQLITE_BUSY");
    writer.join().expect("writer thread");
    assert!(!holding.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(idx.schema_version().unwrap(), 1);
}

#[test]
fn test_index_reopen_preserves_data() {
    let tmp = tempfile::TempDir::new().unwrap();
    {
        let idx = CacheIndex::open(tmp.path()).unwrap();
        idx.record_archive(
            Kind::Packages,
            "https://example.com/pkg.tar.gz",
            "1.0.0",
            "archives/packages/example-pkg/abc123/1.0.0/pkg.tar.gz",
            1024,
            "sha256abc",
        )
        .unwrap();
    }
    // Reopen
    let idx = CacheIndex::open(tmp.path()).unwrap();
    let entry = idx
        .lookup(Kind::Packages, "https://example.com/pkg.tar.gz", "1.0.0")
        .unwrap();
    assert!(entry.is_some());
    let entry = entry.unwrap();
    assert_eq!(entry.archive_bytes, Some(1024));
}

#[test]
fn test_record_archive_then_install_roundtrip() {
    let idx = CacheIndex::open_in_memory().unwrap();
    let url = "https://example.com/tool.tar.gz";

    let entry = idx
        .record_archive(
            Kind::Toolchains,
            url,
            "7.3.0",
            "archives/tool.tar.gz",
            5000,
            "deadbeef",
        )
        .unwrap();
    assert_eq!(entry.kind, Kind::Toolchains);
    assert_eq!(entry.version, "7.3.0");
    assert_eq!(entry.archive_bytes, Some(5000));
    assert!(entry.installed_path.is_none());

    let entry = idx
        .record_install(
            Kind::Toolchains,
            url,
            "7.3.0",
            "installed/toolchains/tool/abc/7.3.0",
            20000,
        )
        .unwrap();
    assert_eq!(entry.archive_bytes, Some(5000)); // archive still there
    assert_eq!(entry.installed_bytes, Some(20000));
    assert!(entry.installed_path.is_some());
}

#[test]
fn test_lookup_returns_none_for_missing() {
    let idx = CacheIndex::open_in_memory().unwrap();
    let result = idx
        .lookup(Kind::Packages, "https://example.com/nope", "1.0.0")
        .unwrap();
    assert!(result.is_none());
}

#[test]
fn test_touch_bumps_use_count() {
    let idx = CacheIndex::open_in_memory().unwrap();
    let entry = idx
        .record_archive(
            Kind::Packages,
            "https://example.com/a",
            "1.0",
            "path",
            100,
            "sha",
        )
        .unwrap();
    assert_eq!(entry.use_count, 0);

    idx.touch(entry.id).unwrap();
    let entry = idx
        .lookup(Kind::Packages, "https://example.com/a", "1.0")
        .unwrap()
        .unwrap();
    assert_eq!(entry.use_count, 1);

    idx.touch(entry.id).unwrap();
    let entry = idx
        .lookup(Kind::Packages, "https://example.com/a", "1.0")
        .unwrap()
        .unwrap();
    assert_eq!(entry.use_count, 2);
}

#[test]
fn test_pin_and_unpin() {
    let idx = CacheIndex::open_in_memory().unwrap();
    let entry = idx
        .record_archive(
            Kind::Packages,
            "https://example.com/a",
            "1.0",
            "path",
            100,
            "sha",
        )
        .unwrap();
    assert_eq!(entry.pinned, 0);

    idx.pin(entry.id, 12345, 1).unwrap();
    let entry = idx
        .lookup(Kind::Packages, "https://example.com/a", "1.0")
        .unwrap()
        .unwrap();
    assert_eq!(entry.pinned, 1);

    // Pin with another PID
    idx.pin(entry.id, 67890, 2).unwrap();
    let entry = idx
        .lookup(Kind::Packages, "https://example.com/a", "1.0")
        .unwrap()
        .unwrap();
    assert_eq!(entry.pinned, 2);

    // Unpin one
    idx.unpin(entry.id, 12345, 1).unwrap();
    let entry = idx
        .lookup(Kind::Packages, "https://example.com/a", "1.0")
        .unwrap()
        .unwrap();
    assert_eq!(entry.pinned, 1);
}

#[test]
fn test_lru_installed_entries_skip_pinned() {
    let idx = CacheIndex::open_in_memory().unwrap();

    // Create two installed entries
    let e1 = idx
        .record_install(
            Kind::Packages,
            "https://example.com/a",
            "1.0",
            "path_a",
            1000,
        )
        .unwrap();
    let _e2 = idx
        .record_install(
            Kind::Packages,
            "https://example.com/b",
            "1.0",
            "path_b",
            2000,
        )
        .unwrap();

    // Pin e1
    idx.pin(e1.id, 99999, 1).unwrap();

    // LRU should only return e2 (unpinned)
    let lru = idx.lru_installed_entries(10).unwrap();
    assert_eq!(lru.len(), 1);
    assert_eq!(lru[0].url, "https://example.com/b");
}

#[test]
fn test_clear_installed_nulls_fields() {
    let idx = CacheIndex::open_in_memory().unwrap();
    let url = "https://example.com/pkg";
    idx.record_archive(Kind::Packages, url, "1.0", "archive_path", 100, "sha")
        .unwrap();
    let entry = idx
        .record_install(Kind::Packages, url, "1.0", "install_path", 500)
        .unwrap();

    idx.clear_installed(entry.id).unwrap();
    let entry = idx.lookup(Kind::Packages, url, "1.0").unwrap().unwrap();
    assert!(entry.installed_path.is_none());
    assert!(entry.installed_bytes.is_none());
    // Archive still present
    assert!(entry.archive_path.is_some());
}

#[test]
fn test_clear_archive_nulls_fields() {
    let idx = CacheIndex::open_in_memory().unwrap();
    let url = "https://example.com/pkg";
    let entry = idx
        .record_archive(Kind::Packages, url, "1.0", "archive_path", 100, "sha")
        .unwrap();

    idx.clear_archive(entry.id).unwrap();
    let entry = idx.lookup(Kind::Packages, url, "1.0").unwrap().unwrap();
    assert!(entry.archive_path.is_none());
    assert!(entry.archive_bytes.is_none());
    assert!(entry.archive_sha256.is_none());
}

#[test]
fn test_delete_entry() {
    let idx = CacheIndex::open_in_memory().unwrap();
    let entry = idx
        .record_archive(
            Kind::Packages,
            "https://example.com/a",
            "1.0",
            "path",
            100,
            "sha",
        )
        .unwrap();
    assert_eq!(idx.entry_count().unwrap(), 1);

    idx.delete_entry(entry.id).unwrap();
    assert_eq!(idx.entry_count().unwrap(), 0);
}

#[test]
fn test_total_bytes_accounting() {
    let idx = CacheIndex::open_in_memory().unwrap();
    assert_eq!(idx.total_archive_bytes().unwrap(), 0);
    assert_eq!(idx.total_installed_bytes().unwrap(), 0);

    idx.record_archive(Kind::Packages, "https://a.com/a", "1.0", "p1", 1000, "s1")
        .unwrap();
    idx.record_archive(Kind::Packages, "https://b.com/b", "1.0", "p2", 2000, "s2")
        .unwrap();
    assert_eq!(idx.total_archive_bytes().unwrap(), 3000);

    idx.record_install(Kind::Toolchains, "https://c.com/c", "1.0", "p3", 5000)
        .unwrap();
    assert_eq!(idx.total_installed_bytes().unwrap(), 5000);
}

#[test]
fn test_reconcile_orphan_row_nulled() {
    let tmp = tempfile::TempDir::new().unwrap();
    let idx = CacheIndex::open(tmp.path()).unwrap();

    let entry = idx
        .record_archive(
            Kind::Packages,
            "https://example.com/orphan",
            "1.0",
            "archives/packages/orphan/hash/1.0/pkg.tar.gz",
            500,
            "sha",
        )
        .unwrap();

    assert!(entry.archive_path.is_some());
    idx.clear_archive(entry.id).unwrap();
    let entry = idx
        .lookup(Kind::Packages, "https://example.com/orphan", "1.0")
        .unwrap()
        .unwrap();
    assert!(entry.archive_path.is_none());
    assert_eq!(idx.entry_count().unwrap(), 1);
}

/// A freshly-migrated database must report every registered migration
/// as applied — regression guard against adding a migration to
/// `MIGRATIONS` but forgetting to record it.
#[test]
fn test_all_migrations_recorded_after_open() {
    let tmp = tempfile::TempDir::new().unwrap();
    let idx = CacheIndex::open(tmp.path()).unwrap();
    let conn = idx.conn.lock().unwrap();
    for m in MIGRATIONS {
        let applied: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM schema_migrations WHERE id = ?1",
                params![m.id],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert!(applied.is_some(), "migration {} not recorded", m.id);
    }
}

/// Existing migration ids are compatibility state. New migrations may be
/// appended, but historical ids must not be renamed or reordered because
/// production databases record them in `schema_migrations`.
#[test]
fn test_existing_migration_ids_remain_append_only() {
    let expected_prefix = ["m001_initial_schema", "m002_add_leases_refcount"];
    let ids: Vec<&str> = MIGRATIONS.iter().map(|m| m.id).collect();

    assert!(
        ids.starts_with(&expected_prefix),
        "existing migration ids must remain a stable prefix"
    );

    let unique_ids: std::collections::HashSet<&str> = ids.iter().copied().collect();
    assert_eq!(
        unique_ids.len(),
        ids.len(),
        "migration ids must remain unique"
    );
}

/// Dead-process leases must not pin cache entries forever. Reaping should
/// remove stale lease rows and refresh the denormalized `entries.pinned`
/// count from the remaining live leases.
#[test]
fn test_dead_pid_lease_reap_clears_pinned_count() {
    let idx = CacheIndex::open_in_memory().unwrap();
    let entry = idx
        .record_archive(
            Kind::Packages,
            "https://example.com/dead-lease",
            "1.0",
            "archives/dead-lease.tar.gz",
            1024,
            "sha256",
        )
        .unwrap();

    let dead_pid = (900_000_u32..1_000_000)
        .find(|pid| !super::pid::is_pid_alive(*pid))
        .expect("test requires an unused high PID") as i64;
    {
        let conn = idx.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO leases (entry_id, holder_pid, holder_nonce, refcount, acquired_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![entry.id, dead_pid, 7_i64, 3_i64, CacheIndex::now_epoch()],
        )
        .unwrap();
        conn.execute(
            "UPDATE entries SET pinned = 3 WHERE id = ?1",
            params![entry.id],
        )
        .unwrap();
    }

    let before = idx
        .lookup(Kind::Packages, "https://example.com/dead-lease", "1.0")
        .unwrap()
        .unwrap();
    assert_eq!(before.pinned, 3);

    assert_eq!(idx.reap_dead_leases().unwrap(), 1);

    let after = idx
        .lookup(Kind::Packages, "https://example.com/dead-lease", "1.0")
        .unwrap()
        .unwrap();
    assert_eq!(after.pinned, 0);

    let conn = idx.conn.lock().unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM leases", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 0);
}

/// Pre-migration schema: `leases` without `refcount`. Opening via
/// `CacheIndex::open` must transparently add the column, and
/// subsequent `pin()` calls must succeed.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "raw connection: hand-crafts the legacy on-disk schema the migration must upgrade"
)]
fn test_legacy_schema_missing_refcount_is_migrated() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db_path = paths::index_path(tmp.path());
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();

    // Hand-craft the legacy schema: leases has no refcount column.
    {
        let raw = Connection::open(&db_path).unwrap();
        raw.execute_batch(
            "CREATE TABLE cache_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE entries (
                id              INTEGER PRIMARY KEY,
                kind            TEXT NOT NULL,
                url             TEXT NOT NULL,
                stem            TEXT NOT NULL,
                hash            TEXT NOT NULL,
                version         TEXT NOT NULL,
                archive_path    TEXT,
                archive_bytes   INTEGER,
                archive_sha256  TEXT,
                installed_path  TEXT,
                installed_bytes INTEGER,
                installed_at    INTEGER,
                archived_at     INTEGER,
                last_used_at    INTEGER NOT NULL,
                use_count       INTEGER NOT NULL DEFAULT 0,
                pinned          INTEGER NOT NULL DEFAULT 0,
                UNIQUE(kind, hash, version)
             );
             CREATE TABLE leases (
                entry_id     INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
                holder_pid   INTEGER NOT NULL,
                holder_nonce INTEGER NOT NULL DEFAULT 0,
                acquired_at  INTEGER NOT NULL,
                PRIMARY KEY(entry_id, holder_pid, holder_nonce)
             );
             INSERT INTO cache_meta(key, value) VALUES ('schema_version', '1');",
        )
        .unwrap();
        // raw goes out of scope → connection closes and file is flushed.
    }

    // Re-open through the normal path. Migrations should run.
    let idx = CacheIndex::open(tmp.path()).unwrap();
    assert!(
        leases_has_refcount(&idx.conn.lock().unwrap()).unwrap(),
        "m002 should have added leases.refcount"
    );

    // pin()/unpin() must now succeed end-to-end.
    let entry = idx
        .record_archive(Kind::Packages, "https://example.com/x", "1.0", "p", 1, "s")
        .unwrap();
    idx.pin(entry.id, 4242, 7).unwrap();
    let entry = idx
        .lookup(Kind::Packages, "https://example.com/x", "1.0")
        .unwrap()
        .unwrap();
    assert_eq!(entry.pinned, 1);
    idx.unpin(entry.id, 4242, 7).unwrap();
}

/// Migrations must be idempotent: opening twice must not re-apply
/// them and must not double-error on the `ALTER TABLE`.
#[test]
fn test_migrations_idempotent_across_reopens() {
    let tmp = tempfile::TempDir::new().unwrap();
    {
        let _idx = CacheIndex::open(tmp.path()).unwrap();
    }
    // Second open must succeed — no "duplicate column name" error.
    let idx = CacheIndex::open(tmp.path()).unwrap();
    assert!(leases_has_refcount(&idx.conn.lock().unwrap()).unwrap());
}

/// A truncated SQLite file (valid header prefix cut short mid-page) must be
/// quarantined and replaced with a fresh index on open.
#[test]
fn test_index_recovers_from_truncated_sqlite_file() {
    let tmp = tempfile::tempdir_in(fbuild_paths::temp_subdir("disk-cache-index-corrupt"))
        .expect("tempdir");
    let root = tmp.path();
    {
        let idx = CacheIndex::open(root).unwrap();
        idx.record_install(Kind::Packages, "https://example.com/a", "1.0", "p", 128)
            .unwrap();
    }

    // Truncate index.sqlite mid-header/page so it still starts with SQLite magic
    // but is structurally invalid.
    let db_path = paths::index_path(root);
    let raw = std::fs::read(&db_path).unwrap();
    assert!(raw.len() > 256);
    let truncated = &raw[..256];
    std::fs::write(&db_path, truncated).unwrap();

    let idx = CacheIndex::open(root).expect("CacheIndex::open must recover from truncated db");
    assert_eq!(idx.entry_count().unwrap(), 0);
    idx.record_install(Kind::Packages, "https://example.com/b", "2.0", "p2", 512)
        .unwrap();
    assert!(
        idx.lookup(Kind::Packages, "https://example.com/b", "2.0")
            .unwrap()
            .is_some()
    );

    let quarantined: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("index.sqlite.corrupt.")
        })
        .collect();
    assert_eq!(quarantined.len(), 1);
    assert_eq!(
        std::fs::read(quarantined[0].path()).unwrap().as_slice(),
        truncated
    );
}

/// A SQLite file whose page 1 header is intact (so PRAGMA journal_mode succeeds)
/// but whose B-tree data page is corrupted must be detected via quick_check,
/// quarantined, and reinitialized.
#[test]
fn test_index_recovers_from_corrupt_btree_page_via_quick_check() {
    let tmp = tempfile::tempdir_in(fbuild_paths::temp_subdir("disk-cache-index-corrupt"))
        .expect("tempdir");
    let root = tmp.path();
    {
        let idx = CacheIndex::open(root).unwrap();
        for i in 0..40 {
            idx.record_install(
                Kind::Packages,
                &format!("https://example.com/pkg-{i}"),
                "1.0",
                &format!("installed/pkg-{i}"),
                1024,
            )
            .unwrap();
        }
    }

    // Overwrite bytes in the last page (leaving page 1 header & sqlite_master intact)
    // to simulate silent B-tree page corruption after power loss.
    let db_path = paths::index_path(root);
    let mut raw = std::fs::read(&db_path).unwrap();
    let page_size = 4096usize;
    assert!(
        raw.len() >= page_size * 2,
        "expected multi-page sqlite db, got {} bytes",
        raw.len()
    );
    let last_page_start = raw.len() - page_size;
    for byte in &mut raw[last_page_start..last_page_start + 64] {
        *byte = 0xFF;
    }
    std::fs::write(&db_path, &raw).unwrap();

    let idx =
        CacheIndex::open(root).expect("CacheIndex::open must recover from corrupt B-tree page");
    assert_eq!(idx.entry_count().unwrap(), 0);

    let quarantined: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("index.sqlite.corrupt.")
        })
        .collect();
    assert_eq!(quarantined.len(), 1);
}

/// Repeated corruptions within the same second must preserve both forensic
/// copies under distinct `index.sqlite.corrupt.*` filenames.
#[test]
fn test_repeated_corruption_preserves_distinct_quarantine_files() {
    let tmp = tempfile::tempdir_in(fbuild_paths::temp_subdir("disk-cache-index-corrupt"))
        .expect("tempdir");
    let root = tmp.path();
    let db_path = paths::index_path(root);

    std::fs::write(&db_path, b"first-corrupt-payload").unwrap();
    drop(CacheIndex::open(root).expect("first recovery"));

    std::fs::write(&db_path, b"second-corrupt-payload").unwrap();
    drop(CacheIndex::open(root).expect("second recovery"));

    let mut payloads: Vec<Vec<u8>> = std::fs::read_dir(root)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("index.sqlite.corrupt.")
        })
        .map(|e| std::fs::read(e.path()).unwrap())
        .collect();
    payloads.sort();
    assert_eq!(
        payloads,
        vec![
            b"first-corrupt-payload".to_vec(),
            b"second-corrupt-payload".to_vec(),
        ]
    );
}

/// Non-corruption SQLite errors (busy, read-only, cantopen) must never trigger
/// quarantine.
#[test]
fn test_is_corruption_error_classification() {
    let corrupt = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        None,
    );
    let notadb = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
        None,
    );
    let busy =
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None);
    let readonly = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY),
        None,
    );
    let cantopen = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
        None,
    );

    assert!(CacheIndex::is_corruption_error(&corrupt));
    assert!(CacheIndex::is_corruption_error(&notadb));
    assert!(!CacheIndex::is_corruption_error(&busy));
    assert!(!CacheIndex::is_corruption_error(&readonly));
    assert!(!CacheIndex::is_corruption_error(&cantopen));
}

#[test]
fn test_record_returns_written_entry_even_if_evicted() {
    let idx = CacheIndex::open_in_memory().unwrap();
    // A trigger removes the row before a separate lookup can see it.
    idx.conn
        .lock()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER evict_insert AFTER INSERT ON entries
             WHEN NEW.version = 'insert'
             BEGIN DELETE FROM entries WHERE id = NEW.id; END;
             CREATE TRIGGER evict_update AFTER UPDATE ON entries
             WHEN NEW.version = 'update'
             BEGIN DELETE FROM entries WHERE id = NEW.id; END;",
        )
        .unwrap();

    let kind = Kind::Packages;
    let url = "https://example.com/package.tar.gz";
    for version in ["insert", "update"] {
        if version == "update" {
            idx.record_install(kind, url, version, "previous", 1)
                .unwrap();
        }
        let archive = idx
            .record_archive(kind, url, version, "archive", 100, "sha")
            .unwrap();
        assert_eq!(archive.archive_path.as_deref(), Some("archive"));
        assert_eq!(archive.archive_bytes, Some(100));
        assert!(idx.lookup(kind, url, version).unwrap().is_none());

        if version == "update" {
            idx.record_archive(kind, url, version, "previous", 1, "old")
                .unwrap();
        }
        let install = idx
            .record_install(kind, url, version, "install", 200)
            .unwrap();
        assert_eq!(install.installed_path.as_deref(), Some("install"));
        assert_eq!(install.installed_bytes, Some(200));
        assert!(idx.lookup(kind, url, version).unwrap().is_none());
    }
}
