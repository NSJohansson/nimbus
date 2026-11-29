// SPDX-License-Identifier: MIT
//! SQLite sync state: which records have been downloaded, keyed by
//! recordName with a name+size+hash dedupe rule.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

/// ~/.local/state/nimbus/sync.db
pub fn db_path() -> Result<PathBuf> {
    Ok(nimbus_auth::state_dir()?.join("sync.db"))
}

pub struct SyncDb {
    /// rusqlite's Connection is Send but not Sync; the mutex makes SyncDb
    /// shareable across the download tasks.
    conn: std::sync::Mutex<Connection>,
}

impl SyncDb {
    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl SyncDb {
    /// Open (creating if needed) the state DB and apply the schema.
    pub fn open() -> Result<Self> {
        Self::open_path(&db_path()?)
    }

    /// Open a state DB at an explicit path (used by tests).
    pub fn open_path(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).context("creating state dir")?;
        }
        let conn = Connection::open(path).context("opening sync.db")?;
        // Don't fail with "database is locked" when another nimbus process
        // holds the DB briefly.
        conn.execute_batch("PRAGMA busy_timeout = 10000;")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS synced (
                record_name   TEXT PRIMARY KEY,
                filename      TEXT NOT NULL,
                hash          TEXT NOT NULL,
                size          INTEGER NOT NULL,
                path          TEXT NOT NULL,
                downloaded_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sync_cursor (
                id          INTEGER PRIMARY KEY CHECK (id = 0),
                cursor      TEXT,
                updated_at  TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS meta (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )?;
        // The DB records local file paths — keep it owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path) {
                let mut perms = meta.permissions();
                perms.set_mode(0o600);
                let _ = std::fs::set_permissions(path, perms);
            }
        }
        Ok(Self {
            conn: std::sync::Mutex::new(conn),
        })
    }

    /// Dedupe rule: skip when the record name is recorded (exact), or the
    /// same filename + size + hash exists (legacy rows). The stored file must
    /// still exist on disk, otherwise the asset is re-downloaded.
    pub fn already_synced(&self, asset: &crate::DownloadItem) -> Result<Option<PathBuf>> {
        let size = i64::try_from(asset.size).context("asset size too large for sqlite")?;
        let guard = self.conn();
        let mut stmt = guard.prepare(
            "SELECT path FROM synced WHERE record_name = ?1
             UNION ALL
             SELECT path FROM synced WHERE filename = ?2 AND size = ?3 AND hash = ?4 AND hash != ''",
        )?;
        let mut rows = stmt.query(params![asset.id, asset.filename, size, asset.checksum])?;
        while let Some(row) = rows.next()? {
            let path: String = row.get(0)?;
            if Path::new(&path).exists() {
                return Ok(Some(PathBuf::from(path)));
            }
        }
        Ok(None)
    }

    pub fn mark_synced(
        &self,
        record_name: &str,
        asset: &crate::DownloadItem,
        path: &Path,
        hash: &str,
    ) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO synced
             (record_name, filename, hash, size, path, downloaded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record_name,
                asset.filename,
                hash,
                i64::try_from(asset.size).context("asset size too large for sqlite")?,
                path.to_string_lossy(),
                chrono::Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Stored CloudKit sync cursor for incremental runs (M4).
    pub fn cursor(&self) -> Result<Option<String>> {
        let guard = self.conn();
        let mut stmt = guard.prepare("SELECT cursor FROM sync_cursor WHERE id = 0")?;
        Ok(stmt.query_row([], |row| row.get(0)).optional()?)
    }

    pub fn set_cursor(&self, cursor: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO sync_cursor (id, cursor, updated_at) VALUES (0, ?1, ?2)",
            params![cursor, chrono::Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Whether the initial full-library baseline has been synced.
    pub fn baseline_done(&self) -> Result<bool> {
        let guard = self.conn();
        let mut stmt = guard.prepare("SELECT value FROM meta WHERE key = 'baseline_done'")?;
        Ok(stmt
            .query_row([], |row| row.get::<_, String>(0))
            .optional()?
            .as_deref()
            == Some("1"))
    }

    pub fn set_baseline_done(&self) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('baseline_done', '1')",
            [],
        )?;
        Ok(())
    }

    pub fn count(&self) -> Result<i64> {
        Ok(self
            .conn()
            .query_row("SELECT COUNT(*) FROM synced", [], |row| row.get(0))?)
    }

    /// Count synced files whose extension matches `exts` (comma-separated, no dot).
    pub fn count_ext(&self, exts: &str) -> Result<i64> {
        let parts: Vec<&str> = exts
            .split(',')
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .collect();
        if parts.is_empty() {
            return Ok(0);
        }
        let pat = parts
            .iter()
            .map(|_| "lower(filename) like ?")
            .collect::<Vec<_>>()
            .join(" OR ");
        let params: Vec<String> = parts.iter().map(|e| format!("%.{e}")).collect();
        Ok(self.conn().query_row(
            &format!("SELECT COUNT(*) FROM synced WHERE {pat}"),
            rusqlite::params_from_iter(params.iter()),
            |row| row.get(0),
        )?)
    }

    /// Count synced photo/video files (by storage path, not extension),
    /// excluding Live Photo sidecars (record_name ends in "-live").
    pub fn count_media(&self) -> Result<i64> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*) FROM synced
             WHERE (path LIKE '%/Pictures/iCloud/%' OR path LIKE '%/Videos/iCloud/%')
               AND record_name NOT LIKE '%-live'",
            [],
            |row| row.get(0),
        )?)
    }

    /// Arbitrary meta value (e.g. the Apple ID stored at login).
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        let guard = self.conn();
        let mut stmt = guard.prepare("SELECT value FROM meta WHERE key = ?1")?;
        Ok(stmt
            .query_row([key], |row| row.get::<_, String>(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    /// Per-category sync toggle (photos/videos/documents), default enabled.
    pub fn category_enabled(&self, cat: &str) -> Result<bool> {
        let guard = self.conn();
        let mut stmt = guard.prepare("SELECT value FROM meta WHERE key = ?1")?;
        Ok(stmt
            .query_row([format!("sync_{cat}")], |row| row.get::<_, String>(0))
            .optional()?
            .as_deref()
            != Some("0"))
    }

    pub fn set_category(&self, cat: &str, enabled: bool) -> Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![format!("sync_{cat}"), if enabled { "1" } else { "0" }],
        )?;
        Ok(())
    }
}
