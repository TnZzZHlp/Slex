use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::config::{
    OcrBackendConfig, OcrEngineConfig, PromptConfig, TranslatorConfig, TranslatorKind,
};
use crate::error::{CoreError, CoreResult};
use crate::types::{ImageData, Language};

const CACHE_SCHEMA_VERSION: i32 = 1;
/// Four-byte ASCII tag `"SLEX"` (`0x534C4558`) stored in SQLite `PRAGMA application_id`
/// to guarantee Slex never mutates another application's SQLite database.
const SLEX_CACHE_APPLICATION_ID: i32 = 0x534C_4558;
/// Short busy timeout so concurrent lock contention degrades quickly instead of stalling UI flows.
const BUSY_TIMEOUT_MS: u64 = 250;

/// Snapshot of persistent cache usage reported to the UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheStats {
    pub translation_entries: u64,
    pub ocr_entries: u64,
    pub db_size_bytes: u64,
}

/// Cached OCR recognition payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedOcrEntry {
    pub text: String,
    pub detected_language: Option<String>,
}

/// SQLite-backed persistent cache for translation and OCR results.
///
/// Reads are strictly read-only (no inline LRU write on the read hot path); all mutations
/// (`put_*`, `touch_*`, `clear_all`) should be serialized through an ordered background worker
/// so business completion events are never blocked on disk writes.
pub struct CacheStore {
    conn: Mutex<Connection>,
    path: Option<PathBuf>,
    access_seq: AtomicI64,
    wal_perms_enforced: AtomicBool,
}

impl CacheStore {
    /// Opens or creates a persistent SQLite cache database at `path`.
    ///
    /// Refuses to open or mutate an existing non-empty SQLite database that does not carry
    /// Slex's `application_id`, or that has a newer unsupported `user_version`.
    pub fn open(path: &Path) -> CoreResult<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        precreate_private_file(path)?;
        let conn = Connection::open(path).map_err(|e| {
            CoreError::Cache(format!(
                "failed to open cache database {}: {e}",
                path.display()
            ))
        })?;
        let store = Self {
            conn: Mutex::new(conn),
            path: Some(path.to_path_buf()),
            access_seq: AtomicI64::new(0),
            wal_perms_enforced: AtomicBool::new(false),
        };
        store.init_schema()?;
        store.restrict_file_permissions()?;
        Ok(store)
    }

    /// Opens an ephemeral in-memory SQLite cache (primarily for tests).
    pub fn open_in_memory() -> CoreResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| CoreError::Cache(format!("failed to open in-memory cache: {e}")))?;
        let store = Self {
            conn: Mutex::new(conn),
            path: None,
            access_seq: AtomicI64::new(0),
            wal_perms_enforced: AtomicBool::new(true),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> CoreResult<()> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
            .map_err(|e| CoreError::Cache(format!("failed to set busy_timeout: {e}")))?;

        // Inspect existing database BEFORE changing any PRAGMA or schema.
        let page_count: i64 = conn
            .pragma_query_value(None, "page_count", |row| row.get(0))
            .map_err(|e| CoreError::Cache(format!("failed to inspect cache database: {e}")))?;
        let app_id: i32 = conn
            .pragma_query_value(None, "application_id", |row| row.get(0))
            .map_err(|e| CoreError::Cache(format!("failed to read application_id: {e}")))?;
        let current_version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|e| CoreError::Cache(format!("failed to read user_version: {e}")))?;

        if page_count > 0 {
            if app_id != SLEX_CACHE_APPLICATION_ID {
                return Err(CoreError::Cache(
                    "existing SQLite file is not a Slex cache database (application_id mismatch)"
                        .into(),
                ));
            }
            if current_version > CACHE_SCHEMA_VERSION {
                return Err(CoreError::Cache(format!(
                    "cache database schema version {current_version} is newer than supported version {CACHE_SCHEMA_VERSION}"
                )));
            }
        }

        // Ownership is now verified (either newly created or matching SLEX application_id).
        // Enforce 0600 permissions BEFORE enabling WAL or mutating the database.
        self.restrict_file_permissions()?;

        if self.path.is_some() {
            conn.pragma_update(None, "journal_mode", "WAL")
                .map_err(|e| CoreError::Cache(format!("failed to enable WAL mode: {e}")))?;
            conn.pragma_update(None, "synchronous", "NORMAL")
                .map_err(|e| CoreError::Cache(format!("failed to set synchronous=NORMAL: {e}")))?;
            let _ = conn.pragma_update(None, "mmap_size", 67_108_864_i64);
        }
        let _ = conn.pragma_update(None, "temp_store", "MEMORY");
        let _ = conn.pragma_update(None, "cache_size", -8000_i64);

        let tx = conn
            .transaction()
            .map_err(|e| CoreError::Cache(format!("failed to start schema transaction: {e}")))?;

        if current_version != CACHE_SCHEMA_VERSION && current_version != 0 {
            tx.execute_batch(
                "DROP TABLE IF EXISTS translation_cache;
                 DROP TABLE IF EXISTS ocr_cache;",
            )
            .map_err(|e| CoreError::Cache(format!("failed to migrate cache schema: {e}")))?;
        }

        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS translation_cache (
                cache_key        TEXT PRIMARY KEY,
                provider_id      TEXT NOT NULL,
                source_lang      TEXT NOT NULL,
                target_lang      TEXT NOT NULL,
                translated_text  TEXT NOT NULL,
                created_at       INTEGER NOT NULL,
                last_accessed_at INTEGER NOT NULL,
                last_access_seq  INTEGER NOT NULL DEFAULT 0,
                expires_at       INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_translation_lru
                ON translation_cache(last_accessed_at, last_access_seq);
            CREATE INDEX IF NOT EXISTS idx_translation_exp
                ON translation_cache(expires_at);
            CREATE INDEX IF NOT EXISTS idx_translation_created
                ON translation_cache(created_at);

            CREATE TABLE IF NOT EXISTS ocr_cache (
                cache_key         TEXT PRIMARY KEY,
                engine_id         TEXT NOT NULL,
                recognized_text   TEXT NOT NULL,
                detected_language TEXT,
                created_at        INTEGER NOT NULL,
                last_accessed_at  INTEGER NOT NULL,
                last_access_seq   INTEGER NOT NULL DEFAULT 0,
                expires_at        INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_ocr_lru
                ON ocr_cache(last_accessed_at, last_access_seq);
            CREATE INDEX IF NOT EXISTS idx_ocr_exp
                ON ocr_cache(expires_at);
            CREATE INDEX IF NOT EXISTS idx_ocr_created
                ON ocr_cache(created_at);",
        )
        .map_err(|e| CoreError::Cache(format!("failed to initialize cache schema: {e}")))?;

        tx.pragma_update(None, "application_id", SLEX_CACHE_APPLICATION_ID)
            .map_err(|e| CoreError::Cache(format!("failed to set application_id: {e}")))?;
        tx.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)
            .map_err(|e| CoreError::Cache(format!("failed to set user_version: {e}")))?;

        let now_ms = unix_now_ms();
        tx.execute(
            "DELETE FROM translation_cache WHERE expires_at IS NOT NULL AND expires_at <= ?1",
            params![now_ms],
        )
        .map_err(|e| CoreError::Cache(format!("failed to purge expired translations: {e}")))?;
        tx.execute(
            "DELETE FROM ocr_cache WHERE expires_at IS NOT NULL AND expires_at <= ?1",
            params![now_ms],
        )
        .map_err(|e| CoreError::Cache(format!("failed to purge expired ocr entries: {e}")))?;

        let max_trans_seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(last_access_seq), 0) FROM translation_cache",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let max_ocr_seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(last_access_seq), 0) FROM ocr_cache",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);

        tx.commit()
            .map_err(|e| CoreError::Cache(format!("failed to commit schema transaction: {e}")))?;
        drop(conn);

        self.access_seq
            .store(max_trans_seq.max(max_ocr_seq), Ordering::SeqCst);
        Ok(())
    }

    fn restrict_file_permissions(&self) -> CoreResult<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let Some(path) = self.path.as_deref() else {
                return Ok(());
            };
            let perms = fs::Permissions::from_mode(0o600);
            for suffix in ["", "-wal", "-shm"] {
                let target = if suffix.is_empty() {
                    path.to_path_buf()
                } else {
                    let mut os = path.as_os_str().to_os_string();
                    os.push(suffix);
                    PathBuf::from(os)
                };
                if let Err(err) = fs::set_permissions(&target, perms.clone())
                    && err.kind() != ErrorKind::NotFound
                {
                    return Err(CoreError::Cache(format!(
                        "failed to enforce 0600 permissions on {}: {err}",
                        target.display()
                    )));
                }
            }
        }
        Ok(())
    }

    fn ensure_wal_permissions_once(&self) -> CoreResult<()> {
        if self.wal_perms_enforced.load(Ordering::Acquire) {
            return Ok(());
        }
        self.restrict_file_permissions()?;
        #[cfg(unix)]
        if let Some(path) = self.path.as_deref() {
            let mut wal_os = path.as_os_str().to_os_string();
            wal_os.push("-wal");
            if PathBuf::from(wal_os).exists() {
                self.wal_perms_enforced.store(true, Ordering::Release);
            }
        }
        #[cfg(not(unix))]
        {
            self.wal_perms_enforced.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn next_access_seq(&self) -> i64 {
        self.access_seq.fetch_add(1, Ordering::SeqCst).saturating_add(1)
    }

    /// Pure read-only lookup for a cached translation, honoring both stored `expires_at`
    /// and the active `ttl_hours`. Does not mutate the database on the read hot path.
    pub fn get_translation(
        &self,
        cache_key: &str,
        ttl_hours: u64,
    ) -> CoreResult<Option<String>> {
        self.get_translation_at(cache_key, ttl_hours, unix_now_ms())
    }

    pub(crate) fn get_translation_at(
        &self,
        cache_key: &str,
        ttl_hours: u64,
        now_ms: i64,
    ) -> CoreResult<Option<String>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT translated_text, created_at, expires_at
                 FROM translation_cache
                 WHERE cache_key = ?1",
            )
            .map_err(|e| CoreError::Cache(format!("failed to prepare translation query: {e}")))?;
        let row: Option<(String, i64, Option<i64>)> = stmt
            .query_row(params![cache_key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
            .map_err(|e| CoreError::Cache(format!("failed to query translation cache: {e}")))?;
        drop(stmt);
        drop(conn);

        let Some((text, created_at, expires_at)) = row else {
            return Ok(None);
        };

        if is_entry_expired(created_at, expires_at, ttl_hours, now_ms) {
            return Ok(None);
        }

        Ok(Some(text))
    }

    /// Updates the LRU access timestamp and monotonic sequence for a translation entry.
    pub fn touch_translation(&self, cache_key: &str) -> CoreResult<()> {
        self.touch_translation_at(cache_key, unix_now_ms())
    }

    pub(crate) fn touch_translation_at(&self, cache_key: &str, now_ms: i64) -> CoreResult<()> {
        let seq = self.next_access_seq();
        let conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        let mut stmt = conn
            .prepare_cached(
                "UPDATE translation_cache SET last_accessed_at = ?1, last_access_seq = ?2 WHERE cache_key = ?3",
            )
            .map_err(|e| CoreError::Cache(format!("failed to prepare translation touch: {e}")))?;
        stmt.execute(params![now_ms, seq, cache_key])
            .map_err(|e| CoreError::Cache(format!("failed to touch translation cache: {e}")))?;
        drop(stmt);
        drop(conn);
        Ok(())
    }

    /// Inserts or replaces a translation cache entry and enforces TTL + LRU bounds atomically.
    #[allow(clippy::too_many_arguments)]
    pub fn put_translation(
        &self,
        cache_key: &str,
        provider_id: &str,
        source_lang: &str,
        target_lang: &str,
        translated_text: &str,
        ttl_hours: u64,
        max_entries: u32,
    ) -> CoreResult<()> {
        self.put_translation_at(
            cache_key,
            provider_id,
            source_lang,
            target_lang,
            translated_text,
            ttl_hours,
            max_entries,
            unix_now_ms(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn put_translation_at(
        &self,
        cache_key: &str,
        provider_id: &str,
        source_lang: &str,
        target_lang: &str,
        translated_text: &str,
        ttl_hours: u64,
        max_entries: u32,
        now_ms: i64,
    ) -> CoreResult<()> {
        if translated_text.trim().is_empty() {
            return Ok(());
        }
        let seq = self.next_access_seq();
        let expires_at = compute_expires_at(now_ms, ttl_hours);
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|e| CoreError::Cache(format!("failed to begin translation write tx: {e}")))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO translation_cache
                        (cache_key, provider_id, source_lang, target_lang, translated_text, created_at, last_accessed_at, last_access_seq, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )
                .map_err(|e| CoreError::Cache(format!("failed to prepare translation write: {e}")))?;
            stmt.execute(params![
                cache_key,
                provider_id,
                source_lang,
                target_lang,
                translated_text,
                now_ms,
                now_ms,
                seq,
                expires_at
            ])
            .map_err(|e| CoreError::Cache(format!("failed to write translation cache: {e}")))?;
        }

        enforce_table_limits(&tx, CacheTable::Translation, ttl_hours, max_entries, now_ms)?;
        tx.commit()
            .map_err(|e| CoreError::Cache(format!("failed to commit translation write tx: {e}")))?;
        drop(conn);
        self.ensure_wal_permissions_once()?;
        Ok(())
    }

    /// Pure read-only lookup for a cached OCR recognition result, honoring both stored
    /// `expires_at` and the active `ttl_hours`.
    pub fn get_ocr(&self, cache_key: &str, ttl_hours: u64) -> CoreResult<Option<CachedOcrEntry>> {
        self.get_ocr_at(cache_key, ttl_hours, unix_now_ms())
    }

    pub(crate) fn get_ocr_at(
        &self,
        cache_key: &str,
        ttl_hours: u64,
        now_ms: i64,
    ) -> CoreResult<Option<CachedOcrEntry>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT recognized_text, detected_language, created_at, expires_at
                 FROM ocr_cache
                 WHERE cache_key = ?1",
            )
            .map_err(|e| CoreError::Cache(format!("failed to prepare ocr query: {e}")))?;
        let row: Option<(String, Option<String>, i64, Option<i64>)> = stmt
            .query_row(params![cache_key], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()
            .map_err(|e| CoreError::Cache(format!("failed to query ocr cache: {e}")))?;
        drop(stmt);
        drop(conn);

        let Some((text, detected_language, created_at, expires_at)) = row else {
            return Ok(None);
        };

        if is_entry_expired(created_at, expires_at, ttl_hours, now_ms) {
            return Ok(None);
        }

        Ok(Some(CachedOcrEntry {
            text,
            detected_language,
        }))
    }

    /// Updates the LRU access timestamp and monotonic sequence for an OCR entry.
    pub fn touch_ocr(&self, cache_key: &str) -> CoreResult<()> {
        self.touch_ocr_at(cache_key, unix_now_ms())
    }

    pub(crate) fn touch_ocr_at(&self, cache_key: &str, now_ms: i64) -> CoreResult<()> {
        let seq = self.next_access_seq();
        let conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        let mut stmt = conn
            .prepare_cached(
                "UPDATE ocr_cache SET last_accessed_at = ?1, last_access_seq = ?2 WHERE cache_key = ?3",
            )
            .map_err(|e| CoreError::Cache(format!("failed to prepare ocr touch: {e}")))?;
        stmt.execute(params![now_ms, seq, cache_key])
            .map_err(|e| CoreError::Cache(format!("failed to touch ocr cache: {e}")))?;
        drop(stmt);
        drop(conn);
        Ok(())
    }

    /// Inserts or replaces an OCR cache entry and enforces TTL + LRU bounds atomically.
    pub fn put_ocr(
        &self,
        cache_key: &str,
        engine_id: &str,
        recognized_text: &str,
        detected_language: Option<&str>,
        ttl_hours: u64,
        max_entries: u32,
    ) -> CoreResult<()> {
        self.put_ocr_at(
            cache_key,
            engine_id,
            recognized_text,
            detected_language,
            ttl_hours,
            max_entries,
            unix_now_ms(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn put_ocr_at(
        &self,
        cache_key: &str,
        engine_id: &str,
        recognized_text: &str,
        detected_language: Option<&str>,
        ttl_hours: u64,
        max_entries: u32,
        now_ms: i64,
    ) -> CoreResult<()> {
        if recognized_text.trim().is_empty() {
            return Ok(());
        }
        let seq = self.next_access_seq();
        let expires_at = compute_expires_at(now_ms, ttl_hours);
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|e| CoreError::Cache(format!("failed to begin ocr write tx: {e}")))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO ocr_cache
                        (cache_key, engine_id, recognized_text, detected_language, created_at, last_accessed_at, last_access_seq, expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(|e| CoreError::Cache(format!("failed to prepare ocr write: {e}")))?;
            stmt.execute(params![
                cache_key,
                engine_id,
                recognized_text,
                detected_language,
                now_ms,
                now_ms,
                seq,
                expires_at
            ])
            .map_err(|e| CoreError::Cache(format!("failed to write ocr cache: {e}")))?;
        }

        enforce_table_limits(&tx, CacheTable::Ocr, ttl_hours, max_entries, now_ms)?;
        tx.commit()
            .map_err(|e| CoreError::Cache(format!("failed to commit ocr write tx: {e}")))?;
        drop(conn);
        self.ensure_wal_permissions_once()?;
        Ok(())
    }

    /// Returns current non-expired entry counts (under `ttl_hours`) and storage footprint.
    pub fn stats(&self, ttl_hours: u64) -> CoreResult<CacheStats> {
        self.stats_at(ttl_hours, unix_now_ms())
    }

    pub(crate) fn stats_at(&self, ttl_hours: u64, now_ms: i64) -> CoreResult<CacheStats> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        let stats = query_stats_locked(&conn, self.path.as_deref(), ttl_hours, now_ms)?;
        drop(conn);
        Ok(stats)
    }

    /// Atomically deletes all cached translation and OCR entries, then best-effort compacts
    /// the database and truncates the WAL file.
    pub fn clear_all(&self) -> CoreResult<CacheStats> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| CoreError::Cache("cache mutex poisoned".into()))?;
        let tx = conn
            .transaction()
            .map_err(|e| CoreError::Cache(format!("failed to begin clear cache tx: {e}")))?;
        tx.execute("DELETE FROM translation_cache", [])
            .map_err(|e| CoreError::Cache(format!("failed to clear translation_cache: {e}")))?;
        tx.execute("DELETE FROM ocr_cache", [])
            .map_err(|e| CoreError::Cache(format!("failed to clear ocr_cache: {e}")))?;
        tx.commit()
            .map_err(|e| CoreError::Cache(format!("failed to commit clear cache tx: {e}")))?;

        // Data is already atomically cleared; compaction & WAL truncation are best-effort.
        if let Err(err) = conn.execute_batch("VACUUM;") {
            warn!(error = %err, "cache cleared successfully, but VACUUM compaction failed");
        }
        if self.path.is_some() {
            match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            }) {
                Ok((busy, log_frames, checkpointed)) => {
                    if busy != 0 {
                        warn!(
                            busy,
                            log_frames,
                            checkpointed,
                            "cache cleared successfully, but WAL truncate checkpoint was busy"
                        );
                    }
                }
                Err(err) => {
                    warn!(error = %err, "cache cleared successfully, but WAL truncate checkpoint failed");
                }
            }
        }

        let stats = query_stats_locked(&conn, self.path.as_deref(), 0, unix_now_ms())?;
        drop(conn);
        self.wal_perms_enforced.store(false, Ordering::Release);
        self.restrict_file_permissions()?;
        Ok(stats)
    }
}

fn query_stats_locked(
    conn: &Connection,
    path: Option<&Path>,
    ttl_hours: u64,
    now_ms: i64,
) -> CoreResult<CacheStats> {
    let min_created_at = min_valid_created_at(now_ms, ttl_hours);
    let trans_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM translation_cache
             WHERE (expires_at IS NULL OR expires_at > ?1)
               AND (?2 IS NULL OR created_at > ?2)",
            params![now_ms, min_created_at],
            |r| r.get(0),
        )
        .map_err(|e| CoreError::Cache(format!("failed to count translation cache: {e}")))?;
    let ocr_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ocr_cache
             WHERE (expires_at IS NULL OR expires_at > ?1)
               AND (?2 IS NULL OR created_at > ?2)",
            params![now_ms, min_created_at],
            |r| r.get(0),
        )
        .map_err(|e| CoreError::Cache(format!("failed to count ocr cache: {e}")))?;

    let db_size_bytes = path.map_or_else(
        || query_sqlite_page_bytes(conn),
        |p| measure_sqlite_files_bytes(p, conn),
    );

    Ok(CacheStats {
        translation_entries: u64::try_from(trans_count).unwrap_or(0),
        ocr_entries: u64::try_from(ocr_count).unwrap_or(0),
        db_size_bytes,
    })
}

fn query_sqlite_page_bytes(conn: &Connection) -> u64 {
    let page_count: i64 = conn
        .pragma_query_value(None, "page_count", |r| r.get(0))
        .unwrap_or(0);
    let page_size: i64 = conn
        .pragma_query_value(None, "page_size", |r| r.get(0))
        .unwrap_or(0);
    let count = u64::try_from(page_count).unwrap_or(0);
    let size = u64::try_from(page_size).unwrap_or(0);
    count.saturating_mul(size)
}

fn measure_sqlite_files_bytes(path: &Path, conn: &Connection) -> u64 {
    let mut total = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let target = if suffix.is_empty() {
            path.to_path_buf()
        } else {
            let mut os = path.as_os_str().to_os_string();
            os.push(suffix);
            PathBuf::from(os)
        };
        match fs::metadata(&target) {
            Ok(meta) => total = total.saturating_add(meta.len()),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                warn!(path = %target.display(), error = %err, "failed to stat cache file; falling back to sqlite page size");
                return query_sqlite_page_bytes(conn);
            }
        }
    }
    total
}

#[derive(Clone, Copy)]
enum CacheTable {
    Translation,
    Ocr,
}

impl CacheTable {
    const fn name(self) -> &'static str {
        match self {
            Self::Translation => "translation_cache",
            Self::Ocr => "ocr_cache",
        }
    }

    const fn expire_by_expires_at_sql(self) -> &'static str {
        match self {
            Self::Translation => {
                "DELETE FROM translation_cache WHERE expires_at IS NOT NULL AND expires_at <= ?1"
            }
            Self::Ocr => "DELETE FROM ocr_cache WHERE expires_at IS NOT NULL AND expires_at <= ?1",
        }
    }

    const fn expire_by_created_at_sql(self) -> &'static str {
        match self {
            Self::Translation => "DELETE FROM translation_cache WHERE created_at <= ?1",
            Self::Ocr => "DELETE FROM ocr_cache WHERE created_at <= ?1",
        }
    }

    const fn count_sql(self) -> &'static str {
        match self {
            Self::Translation => "SELECT COUNT(*) FROM translation_cache",
            Self::Ocr => "SELECT COUNT(*) FROM ocr_cache",
        }
    }

    const fn evict_lru_sql(self) -> &'static str {
        match self {
            Self::Translation => {
                "DELETE FROM translation_cache WHERE cache_key IN (
                    SELECT cache_key FROM translation_cache
                    ORDER BY last_accessed_at ASC, last_access_seq ASC, created_at ASC, cache_key ASC
                    LIMIT ?1
                )"
            }
            Self::Ocr => {
                "DELETE FROM ocr_cache WHERE cache_key IN (
                    SELECT cache_key FROM ocr_cache
                    ORDER BY last_accessed_at ASC, last_access_seq ASC, created_at ASC, cache_key ASC
                    LIMIT ?1
                )"
            }
        }
    }
}

fn enforce_table_limits(
    tx: &rusqlite::Transaction<'_>,
    table: CacheTable,
    ttl_hours: u64,
    max_entries: u32,
    now_ms: i64,
) -> CoreResult<()> {
    let table_name = table.name();
    // Split into two indexed range deletes so SQLite uses `idx_*_exp` and `idx_*_created`
    // instead of a full table scan from an `OR` predicate.
    {
        let mut stmt = tx
            .prepare_cached(table.expire_by_expires_at_sql())
            .map_err(|e| CoreError::Cache(format!("failed to prepare expire in {table_name}: {e}")))?;
        stmt.execute(params![now_ms])
            .map_err(|e| CoreError::Cache(format!("failed to expire rows in {table_name}: {e}")))?;
    }
    if let Some(min_created_at) = min_valid_created_at(now_ms, ttl_hours) {
        let mut stmt = tx
            .prepare_cached(table.expire_by_created_at_sql())
            .map_err(|e| {
                CoreError::Cache(format!("failed to prepare ttl expire in {table_name}: {e}"))
            })?;
        stmt.execute(params![min_created_at]).map_err(|e| {
            CoreError::Cache(format!("failed to expire ttl rows in {table_name}: {e}"))
        })?;
    }

    let remaining: i64 = {
        let mut stmt = tx
            .prepare_cached(table.count_sql())
            .map_err(|e| CoreError::Cache(format!("failed to prepare count {table_name}: {e}")))?;
        stmt.query_row([], |r| r.get(0))
            .map_err(|e| CoreError::Cache(format!("failed to count {table_name}: {e}")))?
    };
    let max_i64 = i64::from(max_entries);
    let excess = remaining.saturating_sub(max_i64);
    if excess > 0 {
        let mut stmt = tx
            .prepare_cached(table.evict_lru_sql())
            .map_err(|e| CoreError::Cache(format!("failed to prepare evict {table_name}: {e}")))?;
        stmt.execute(params![excess]).map_err(|e| {
            CoreError::Cache(format!("failed to evict LRU rows from {table_name}: {e}"))
        })?;
    }
    Ok(())
}

fn unix_now_ms() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)
}

fn ttl_hours_to_ms(ttl_hours: u64) -> Option<i64> {
    if ttl_hours == 0 {
        return None;
    }
    Some(i64::try_from(ttl_hours.saturating_mul(3_600_000)).unwrap_or(i64::MAX))
}

fn compute_expires_at(now_ms: i64, ttl_hours: u64) -> Option<i64> {
    ttl_hours_to_ms(ttl_hours).map(|ttl_ms| now_ms.saturating_add(ttl_ms))
}

fn min_valid_created_at(now_ms: i64, ttl_hours: u64) -> Option<i64> {
    ttl_hours_to_ms(ttl_hours).map(|ttl_ms| now_ms.saturating_sub(ttl_ms))
}

fn is_entry_expired(
    created_at: i64,
    expires_at: Option<i64>,
    ttl_hours: u64,
    now_ms: i64,
) -> bool {
    if let Some(exp) = expires_at
        && now_ms >= exp
    {
        return true;
    }
    if let Some(ttl_ms) = ttl_hours_to_ms(ttl_hours)
        && now_ms >= created_at.saturating_add(ttl_ms)
    {
        return true;
    }
    false
}

fn hash_str(hasher: &mut blake3::Hasher, s: &str) {
    let len = u64::try_from(s.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(s.as_bytes());
}

fn hash_opt_str(hasher: &mut blake3::Hasher, opt: Option<&str>) {
    match opt {
        Some(s) => {
            hasher.update(&[1]);
            hash_str(hasher, s);
        }
        None => {
            hasher.update(&[0]);
        }
    }
}

fn hash_language(hasher: &mut blake3::Hasher, lang: &Language) {
    let tag: u8 = match lang {
        Language::Auto => 0,
        Language::ZhCn => 1,
        Language::ZhTw => 2,
        Language::En => 3,
        Language::Ja => 4,
        Language::Ko => 5,
        Language::Fr => 6,
        Language::De => 7,
        Language::Es => 8,
        Language::Ru => 9,
        Language::Pt => 10,
        Language::It => 11,
        Language::Ar => 12,
        Language::Custom(_) => 255,
    };
    hasher.update(&[tag]);
    if let Language::Custom(custom) = lang {
        hash_str(hasher, custom);
    }
}

/// Computes a deterministic fingerprint of translator parameters that affect output.
///
/// Intentionally excludes `api_key` so credential rotation does not invalidate valid cache entries.
/// Returns `None` for non-cacheable engines (such as a `Mock` configured with `simulate_error`).
pub fn translator_config_fingerprint(
    cfg: &TranslatorConfig,
    prompts: &PromptConfig,
) -> Option<String> {
    let mut hasher = blake3::Hasher::new();
    hash_str(&mut hasher, "slex:provider-cfg:v2");
    match &cfg.kind {
        TranslatorKind::Google { endpoint } => {
            hash_str(&mut hasher, "google");
            hash_str(&mut hasher, endpoint.trim());
        }
        TranslatorKind::DeepL {
            endpoint,
            is_deeplx,
            ..
        } => {
            hash_str(&mut hasher, "deepl");
            hash_str(&mut hasher, endpoint);
            hasher.update(&[u8::from(*is_deeplx)]);
        }
        TranslatorKind::OpenAi {
            base_url,
            model,
            system_prompt,
            user_prompt_template,
            active_prompt_id,
            temperature,
            stream,
            ..
        } => {
            let (effective_system, effective_user) = prompts.resolve_translation_prompt(
                active_prompt_id.as_deref(),
                system_prompt,
                user_prompt_template,
            );
            hash_str(&mut hasher, "openai");
            hash_str(&mut hasher, base_url.trim_end_matches('/'));
            // `model` is sent verbatim in OpenAI JSON payloads.
            hash_str(&mut hasher, model);
            hash_str(&mut hasher, effective_system);
            hash_str(&mut hasher, effective_user);
            let canonical_temp = if *temperature == 0.0 {
                0.0_f32.to_bits()
            } else {
                temperature.to_bits()
            };
            hasher.update(&canonical_temp.to_le_bytes());
            hasher.update(&[u8::from(*stream)]);
        }
        TranslatorKind::Mock { simulate_error, .. } => {
            if simulate_error.is_some() {
                return None;
            }
            hash_str(&mut hasher, "mock");
            hash_str(&mut hasher, &cfg.id);
        }
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// Computes a deterministic fingerprint of OCR engine parameters that affect recognition output.
///
/// Intentionally excludes `api_key`. Effective `language_hint` is folded into `ocr_cache_key`.
pub fn ocr_config_fingerprint(
    cfg: &OcrEngineConfig,
    prompts: &PromptConfig,
    native_backend: Option<(&str, &str)>,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_str(&mut hasher, "slex:ocr-cfg:v2");
    match &cfg.kind {
        OcrBackendConfig::SystemNative { .. } => {
            hash_str(&mut hasher, "system_native");
            hash_str(&mut hasher, std::env::consts::OS);
            hash_opt_str(&mut hasher, native_backend.map(|(id, _)| id));
            hash_opt_str(&mut hasher, native_backend.map(|(_, name)| name));
        }
        OcrBackendConfig::VlmOpenAi {
            base_url,
            model,
            prompt,
            active_prompt_id,
            ..
        } => {
            let effective_prompt = prompts.resolve_ocr_prompt(active_prompt_id.as_deref(), prompt);
            hash_str(&mut hasher, "vlm_openai");
            hash_str(&mut hasher, base_url.trim_end_matches('/'));
            // `model` is sent verbatim in VLM JSON payloads.
            hash_str(&mut hasher, model);
            hash_str(&mut hasher, effective_prompt);
        }
        OcrBackendConfig::PaddleOcrLocal { variant, .. } => {
            hash_str(&mut hasher, "paddle_ocr_local");
            hash_str(&mut hasher, variant.as_str());
            hash_str(
                &mut hasher,
                crate::ocr::paddle_models::variant_cache_digest(*variant),
            );
        }
        OcrBackendConfig::PaddleOcrApi {
            api_url,
            model,
            use_doc_orientation_classify,
            use_doc_unwarping,
            use_textline_orientation,
            ..
        } => {
            hash_str(&mut hasher, "paddle_ocr_api");
            hash_str(&mut hasher, api_url.trim_end_matches('/'));
            hash_str(&mut hasher, model.trim());
            hasher.update(&[
                u8::from(*use_doc_orientation_classify),
                u8::from(*use_doc_unwarping),
                u8::from(*use_textline_orientation),
            ]);
        }
        OcrBackendConfig::Mock { fixed_text } => {
            hash_str(&mut hasher, "mock");
            hash_str(&mut hasher, fixed_text);
        }
    }
    hasher.finalize().to_hex().to_string()
}

fn precreate_private_file(path: &Path) -> CoreResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => Ok(()),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(CoreError::Io(err)),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Computes the exact cache key for a translation request.
pub fn translation_cache_key(
    provider_fingerprint: &str,
    source_lang: &Language,
    target_lang: &Language,
    cleaned_text: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hash_str(&mut hasher, "slex:trans:v2");
    hash_str(&mut hasher, provider_fingerprint);
    hash_language(&mut hasher, source_lang);
    hash_language(&mut hasher, target_lang);
    hash_str(&mut hasher, cleaned_text);
    hasher.finalize().to_hex().to_string()
}

/// Computes the exact cache key for an OCR request from cropped RGBA8 image pixels and engine parameters.
pub fn ocr_cache_key(
    engine_fingerprint: &str,
    language_hint: Option<&str>,
    image: &ImageData,
) -> String {
    let img_hash = image.rgba_blake3_hash();
    let mut hasher = blake3::Hasher::new();
    hash_str(&mut hasher, "slex:ocr:v2");
    hash_str(&mut hasher, engine_fingerprint);
    hash_opt_str(
        &mut hasher,
        language_hint.map(str::trim).filter(|s| !s.is_empty()),
    );
    hasher.update(&image.width().to_le_bytes());
    hasher.update(&image.height().to_le_bytes());
    hasher.update(img_hash);
    hasher.finalize().to_hex().to_string()
}

/// Resolves `<data_dir>/slex-cache.db` alongside `config.toml`.
pub fn default_cache_path_for_config(config_path: &Path) -> PathBuf {
    let base = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    base.join("slex-cache.db")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_openai_cfg(
        model: &str,
        api_key: &str,
        prompt: &str,
        stream: bool,
    ) -> TranslatorConfig {
        TranslatorConfig {
            id: "openai".into(),
            name: "OpenAI".into(),
            enabled: true,
            kind: TranslatorKind::OpenAi {
                base_url: "https://api.openai.com/v1".into(),
                api_key: api_key.into(),
                model: model.into(),
                system_prompt: prompt.into(),
                user_prompt_template: "Translate {text}".into(),
                active_prompt_id: None,
                temperature: 0.2,
                stream,
            },
        }
    }

    #[test]
    fn translation_cache_persists_across_reopen() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("slex-cache.db");
        let prompts = PromptConfig::default();
        let fp = translator_config_fingerprint(
            &sample_openai_cfg("gpt-4o-mini", "k1", "sys", true),
            &prompts,
        )
        .unwrap();
        let key = translation_cache_key(&fp, &Language::En, &Language::ZhCn, "hello world");

        {
            let store = CacheStore::open(&db_path).unwrap();
            assert_eq!(store.get_translation(&key, 168).unwrap(), None);
            store
                .put_translation(&key, "openai", "en", "zh-CN", "你好世界", 168, 2000)
                .unwrap();
            assert_eq!(
                store.get_translation(&key, 168).unwrap().as_deref(),
                Some("你好世界")
            );
        }

        let reopened = CacheStore::open(&db_path).unwrap();
        assert_eq!(
            reopened.get_translation(&key, 168).unwrap().as_deref(),
            Some("你好世界")
        );
        let stats = reopened.stats(168).unwrap();
        assert_eq!(stats.translation_entries, 1);
        assert_eq!(stats.ocr_entries, 0);
        assert!(stats.db_size_bytes > 0);
    }

    #[test]
    fn refuses_to_open_foreign_sqlite_database_or_newer_schema() {
        let dir = tempdir().unwrap();
        let foreign_path = dir.path().join("other-app.db");
        {
            let conn = Connection::open(&foreign_path).unwrap();
            conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)", [])
                .unwrap();
            conn.execute("INSERT INTO users (id, name) VALUES (1, 'alice')", [])
                .unwrap();
        }

        let err = CacheStore::open(&foreign_path).err().unwrap();
        assert!(err.to_string().contains("application_id mismatch"));

        // Foreign table and data MUST remain untouched.
        let conn = Connection::open(&foreign_path).unwrap();
        let name: String = conn
            .query_row("SELECT name FROM users WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "alice");

        // Newer schema version must also be refused without dropping tables.
        let future_path = dir.path().join("future-slex.db");
        {
            let store = CacheStore::open(&future_path).unwrap();
            store
                .put_translation("k1", "g", "en", "zh-CN", "v1", 0, 100)
                .unwrap();
        }
        {
            let conn = Connection::open(&future_path).unwrap();
            conn.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION + 1)
                .unwrap();
        }
        let err = CacheStore::open(&future_path).err().unwrap();
        assert!(err.to_string().contains("newer than supported"));
        let conn = Connection::open(&future_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM translation_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn fingerprint_ignores_api_key_but_distinguishes_model_prompt_stream_and_language_variant() {
        let prompts = PromptConfig::default();
        let base = sample_openai_cfg("gpt-4o-mini", "sk-aaa", "sys1", true);
        let diff_key = sample_openai_cfg("gpt-4o-mini", "sk-bbb", "sys1", true);
        let diff_model = sample_openai_cfg("gpt-4o", "sk-aaa", "sys1", true);
        let diff_prompt = sample_openai_cfg("gpt-4o-mini", "sk-aaa", "sys2", true);
        let diff_stream = sample_openai_cfg("gpt-4o-mini", "sk-aaa", "sys1", false);

        assert_eq!(
            translator_config_fingerprint(&base, &prompts),
            translator_config_fingerprint(&diff_key, &prompts)
        );
        assert_ne!(
            translator_config_fingerprint(&base, &prompts),
            translator_config_fingerprint(&diff_model, &prompts)
        );
        assert_ne!(
            translator_config_fingerprint(&base, &prompts),
            translator_config_fingerprint(&diff_prompt, &prompts)
        );
        assert_ne!(
            translator_config_fingerprint(&base, &prompts),
            translator_config_fingerprint(&diff_stream, &prompts)
        );

        let fp = translator_config_fingerprint(&base, &prompts).unwrap();
        let k_en = translation_cache_key(&fp, &Language::En, &Language::ZhCn, "hi");
        let k_custom =
            translation_cache_key(&fp, &Language::Custom("en".into()), &Language::ZhCn, "hi");
        assert_ne!(k_en, k_custom);
    }

    #[test]
    fn ocr_cache_key_changes_on_single_pixel_hint_or_native_backend_change() {
        let prompts = PromptConfig::default();
        let cfg = OcrEngineConfig {
            id: "vlm".into(),
            name: "VLM".into(),
            enabled: true,
            kind: OcrBackendConfig::VlmOpenAi {
                base_url: "https://api.openai.com/v1".into(),
                api_key: "secret".into(),
                model: "gpt-4o".into(),
                prompt: "Extract text".into(),
                active_prompt_id: None,
            },
        };
        let fp = ocr_config_fingerprint(&cfg, &prompts, None);
        let img1 = ImageData::new_rgba(2, 2, vec![10; 16]).unwrap();
        let mut pixels2 = vec![10; 16];
        pixels2[15] = 11;
        let img2 = ImageData::new_rgba(2, 2, pixels2).unwrap();

        let k1 = ocr_cache_key(&fp, Some("en"), &img1);
        let k2 = ocr_cache_key(&fp, Some("en"), &img2);
        let k3 = ocr_cache_key(&fp, Some("zh-Hans"), &img1);

        assert_ne!(k1, k2);
        assert_ne!(k1, k3);

        let sys_cfg = OcrEngineConfig {
            id: "system_native".into(),
            name: "System".into(),
            enabled: true,
            kind: OcrBackendConfig::SystemNative {
                language_hint: None,
            },
        };
        assert_ne!(
            ocr_config_fingerprint(&sys_cfg, &prompts, Some(("system_native_ocr", "Windows OCR"))),
            ocr_config_fingerprint(
                &sys_cfg,
                &prompts,
                Some(("system_native_ocr", "Apple Vision"))
            )
        );
    }

    #[test]
    fn prompt_preset_fingerprint_tracks_effective_content_only() {
        let mut prompts = PromptConfig::default();
        prompts
            .translation
            .push(crate::config::TranslationPromptPreset {
                id: "p1".into(),
                name: "Formal".into(),
                system_prompt: "Formal sys".into(),
                user_prompt_template: "Translate: {text}".into(),
            });
        prompts.ocr.push(crate::config::OcrPromptPreset {
            id: "o1".into(),
            name: "Math".into(),
            prompt: "Extract math only".into(),
        });

        let mut oai = sample_openai_cfg("gpt-4o-mini", "sk-aaa", "sys1", true);
        let fp_oai_default = translator_config_fingerprint(&oai, &prompts);

        // Stale/missing active_prompt_id resolves to default prompt -> identical fingerprint.
        if let TranslatorKind::OpenAi {
            active_prompt_id, ..
        } = &mut oai.kind
        {
            *active_prompt_id = Some("nonexistent".into());
        }
        assert_eq!(
            translator_config_fingerprint(&oai, &prompts),
            fp_oai_default
        );

        // Switching to custom preset changes fingerprint.
        if let TranslatorKind::OpenAi {
            active_prompt_id, ..
        } = &mut oai.kind
        {
            *active_prompt_id = Some("p1".into());
        }
        let fp_oai_p1 = translator_config_fingerprint(&oai, &prompts);
        assert_ne!(fp_oai_default, fp_oai_p1);

        // Renaming preset does NOT invalidate fingerprint.
        prompts.translation[0].name = "Renamed Formal".into();
        assert_eq!(translator_config_fingerprint(&oai, &prompts), fp_oai_p1);

        // Editing user_prompt_template DOES change fingerprint.
        prompts.translation[0].user_prompt_template = "Strict: {text}".into();
        assert_ne!(translator_config_fingerprint(&oai, &prompts), fp_oai_p1);

        // VLM OCR preset fingerprint changes when active_prompt_id switches or body edits.
        let mut vlm = OcrEngineConfig {
            id: "vlm".into(),
            name: "VLM".into(),
            enabled: true,
            kind: OcrBackendConfig::VlmOpenAi {
                base_url: "https://api.openai.com/v1".into(),
                api_key: "secret".into(),
                model: "gpt-4o".into(),
                prompt: "Extract text".into(),
                active_prompt_id: None,
            },
        };
        let fp_vlm_default = ocr_config_fingerprint(&vlm, &prompts, None);
        if let OcrBackendConfig::VlmOpenAi {
            active_prompt_id, ..
        } = &mut vlm.kind
        {
            *active_prompt_id = Some("o1".into());
        }
        let fp_vlm_o1 = ocr_config_fingerprint(&vlm, &prompts, None);
        assert_ne!(fp_vlm_default, fp_vlm_o1);
        prompts.ocr[0].name = "Math Renamed".into();
        assert_eq!(ocr_config_fingerprint(&vlm, &prompts, None), fp_vlm_o1);
        prompts.ocr[0].prompt = "Extract formulas as KaTeX".into();
        assert_ne!(ocr_config_fingerprint(&vlm, &prompts, None), fp_vlm_o1);
    }

    #[test]
    fn ttl_expiration_same_ms_lru_and_shortened_ttl_stats_work_deterministically() {
        let store = CacheStore::open_in_memory().unwrap();
        let t0 = 1_700_000_000_000_i64;

        // Same-millisecond writes + touch must still preserve exact LRU order via monotonic seq.
        store
            .put_translation_at("k1", "g", "en", "zh-CN", "v1", 720, 2, t0)
            .unwrap();
        store
            .put_translation_at("k2", "g", "en", "zh-CN", "v2", 720, 2, t0)
            .unwrap();
        store.touch_translation_at("k1", t0).unwrap();

        // Inserting k3 with max_entries=2 must evict k2, keeping k1 and k3.
        store
            .put_translation_at("k3", "g", "en", "zh-CN", "v3", 720, 2, t0)
            .unwrap();
        assert_eq!(store.get_translation_at("k2", 720, t0).unwrap(), None);
        assert_eq!(
            store.get_translation_at("k1", 720, t0).unwrap().as_deref(),
            Some("v1")
        );
        assert_eq!(
            store.get_translation_at("k3", 720, t0).unwrap().as_deref(),
            Some("v3")
        );

        // Shortening TTL to 24h makes entries at t0 expire at t0 + 24h in both get and stats.
        let after_24h = t0 + 86_400_000;
        assert_eq!(store.get_translation_at("k1", 24, after_24h).unwrap(), None);
        assert_eq!(store.stats_at(24, after_24h).unwrap().translation_entries, 0);
        // Under 720h they are still valid.
        assert_eq!(
            store.stats_at(720, after_24h).unwrap().translation_entries,
            2
        );
    }

    #[test]
    fn clear_all_empties_both_tables() {
        let store = CacheStore::open_in_memory().unwrap();
        store
            .put_translation("tk", "g", "en", "zh-CN", "hello", 0, 100)
            .unwrap();
        store
            .put_ocr("ok", "sys", "recognized", Some("en"), 0, 100)
            .unwrap();
        assert_eq!(store.stats(0).unwrap().translation_entries, 1);
        assert_eq!(store.stats(0).unwrap().ocr_entries, 1);

        let cleared = store.clear_all().unwrap();
        assert_eq!(cleared.translation_entries, 0);
        assert_eq!(cleared.ocr_entries, 0);
    }
}
