use serde::Serialize;
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Database {
    pub pool: SqlitePool,
    pub images_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageCleanupPreview {
    pub days: i64,
    pub count: i64,
    pub bytes: u64,
    pub protected_count: i64,
    pub oldest_created_at: Option<String>,
    pub newest_created_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClipCleanupPreview {
    pub days: i64,
    pub count: i64,
    pub bytes: u64,
    pub protected_count: i64,
    pub oldest_created_at: Option<String>,
    pub newest_created_at: Option<String>,
}

fn is_hex_hash(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

fn is_managed_image_file(filename: &str) -> bool {
    if let Some(hash) = filename.strip_suffix(".png") {
        return is_hex_hash(hash);
    }
    if let Some(hash) = filename.strip_suffix("_thumb.jpg") {
        return is_hex_hash(hash);
    }
    false
}

fn sqlite_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn backup_related_db_file(src: &str, dst: &str) {
    if std::path::Path::new(src).exists() {
        if let Err(e) = std::fs::rename(src, dst) {
            log::warn!("DB repair: could not backup related file {}: {}", src, e);
        }
    }
}

impl Database {
    pub async fn new(db_path: &str, data_dir: &std::path::Path) -> Self {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(5));

        // SQLite WAL mode supports concurrent readers with one writer, so a small pool
        // lets lookups (settings, app icons, folder counts) run while a write is in flight.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(4)
            .after_connect(|conn, _meta| {
                Box::pin(async move {
                    // Per-connection PRAGMAs — applied to every connection in the pool
                    // 2 MB per connection (×4 pool connections). Reads are served
                    // through the 64 MB mmap below, i.e. the OS file cache, so a
                    // large private page cache mostly duplicated those pages — at
                    // 8 MB each it could pin up to 32 MB of the app's RAM.
                    if let Err(e) = sqlx::query("PRAGMA cache_size = -2000")
                        .execute(&mut *conn)
                        .await
                    {
                        log::warn!("PRAGMA cache_size failed: {}", e);
                    }
                    if let Err(e) = sqlx::query("PRAGMA temp_store = MEMORY")
                        .execute(&mut *conn)
                        .await
                    {
                        log::warn!("PRAGMA temp_store failed: {}", e);
                    }
                    if let Err(e) = sqlx::query("PRAGMA mmap_size = 67108864")
                        .execute(&mut *conn)
                        .await
                    {
                        log::warn!("PRAGMA mmap_size failed: {}", e);
                    }
                    if let Err(e) = sqlx::query("PRAGMA foreign_keys = ON")
                        .execute(&mut *conn)
                        .await
                    {
                        log::warn!("PRAGMA foreign_keys failed: {}", e);
                    }
                    Ok(())
                })
            })
            .connect_with(options)
            .await
            .expect("Failed to connect to database");

        let images_dir = data_dir.join("images");
        std::fs::create_dir_all(&images_dir).ok();

        Self { pool, images_dir }
    }

    /// Re-scan all text clips and update is_sensitive based on current detection rules.
    /// Uses batched SQL updates (500 per batch) instead of individual UPDATE per row.
    /// Returns (rows_updated, total_scanned).
    pub async fn rescan_sensitive(&self) -> (u64, usize) {
        let detection_enabled = self
            .get_setting("sensitive_detection")
            .await
            .unwrap_or(None)
            .and_then(|value| value.parse::<bool>().ok())
            .unwrap_or(true);

        let rows: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, text_preview FROM clips WHERE clip_type = 'text'")
                .fetch_all(&self.pool)
                .await
                .unwrap_or_default();

        let total = rows.len();

        if !detection_enabled {
            let updated = sqlx::query("UPDATE clips SET is_sensitive = 0 WHERE is_sensitive = 1")
                .execute(&self.pool)
                .await
                .map(|result| result.rows_affected())
                .unwrap_or(0);
            if updated > 0 {
                log::info!(
                    "RESCAN: Cleared is_sensitive on {} clips because detection is disabled",
                    updated
                );
            }
            return (updated, total);
        }

        // Classify all clips first, then batch-update
        let mut to_sensitive: Vec<i64> = Vec::new();
        let mut to_not_sensitive: Vec<i64> = Vec::new();
        for (id, preview) in &rows {
            if crate::clipboard::detect_sensitive(preview).is_some() {
                to_sensitive.push(*id);
            } else {
                to_not_sensitive.push(*id);
            }
        }

        let mut updated = 0u64;
        const BATCH_SIZE: usize = 500;

        // Batch update: set is_sensitive = 1 where currently 0
        for chunk in to_sensitive.chunks(BATCH_SIZE) {
            let placeholders: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "UPDATE clips SET is_sensitive = 1 WHERE is_sensitive = 0 AND id IN ({})",
                placeholders
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
            for id in chunk {
                query = query.bind(id);
            }
            if let Ok(r) = query.execute(&self.pool).await {
                updated += r.rows_affected();
            }
        }

        // Batch update: set is_sensitive = 0 where currently 1
        for chunk in to_not_sensitive.chunks(BATCH_SIZE) {
            let placeholders: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "UPDATE clips SET is_sensitive = 0 WHERE is_sensitive = 1 AND id IN ({})",
                placeholders
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
            for id in chunk {
                query = query.bind(id);
            }
            if let Ok(r) = query.execute(&self.pool).await {
                updated += r.rows_affected();
            }
        }

        if updated > 0 {
            log::info!("RESCAN: Updated is_sensitive on {} clips", updated);
        }
        (updated, total)
    }

    /// Graceful shutdown: checkpoint WAL, optimize query planner, and close all connections.
    /// WAL checkpoint ensures all data is flushed to the main DB file,
    /// preventing corruption if the process is killed before the next checkpoint.
    pub async fn shutdown(&self) {
        // Checkpoint WAL → flush all pending writes to main DB file
        if let Err(e) = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await
        {
            log::warn!("Shutdown: WAL checkpoint failed (non-fatal): {}", e);
        } else {
            log::info!("Shutdown: WAL checkpoint complete");
        }
        sqlx::query("PRAGMA optimize")
            .execute(&self.pool)
            .await
            .ok();
        self.pool.close().await;
    }

    /// Check database integrity on startup. Returns true if DB is healthy.
    /// If corrupt, attempts a non-destructive copy repair and only swaps files
    /// after the repaired DB passes integrity_check.
    pub async fn check_and_repair(db_path: &str, data_dir: &std::path::Path) -> bool {
        // Quick integrity check (limited to first error)
        let pool = match sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite:{}", db_path))
            .await
        {
            Ok(p) => p,
            Err(e) => {
                log::error!("DB integrity: cannot open DB for check: {}", e);
                return false;
            }
        };

        let result: Result<String, _> = sqlx::query_scalar("PRAGMA integrity_check(1)")
            .fetch_one(&pool)
            .await;
        pool.close().await;

        match result {
            Ok(ref s) if s == "ok" => {
                log::info!("DB integrity: OK");
                true
            }
            Ok(ref s) => {
                log::error!("DB integrity: FAILED — {}", s);
                Self::attempt_repair(db_path, data_dir).await
            }
            Err(e) => {
                log::error!("DB integrity: check error — {}", e);
                Self::attempt_repair(db_path, data_dir).await
            }
        }
    }

    /// Attempt to repair a corrupt DB by vacuuming readable data into a new file.
    /// Returns true only if the repaired database passes integrity_check.
    async fn attempt_repair(db_path: &str, _data_dir: &std::path::Path) -> bool {
        log::info!("DB repair: attempting non-destructive copy repair...");

        let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
        let backup_path = format!("{}.corrupt-{}", db_path, stamp);
        let repaired_path = format!("{}.repaired-{}", db_path, stamp);

        // Open corrupt DB read-only. If SQLite can still read the file, VACUUM
        // INTO produces a compact copy containing real rows, not just schema.
        let src_opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db_path)
            .read_only(true);
        let src_pool = match sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(src_opts)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                log::error!("DB repair: cannot open corrupt DB: {}", e);
                return false;
            }
        };

        let _ = std::fs::remove_file(&repaired_path);
        let repaired_sql = sqlite_string_literal(&repaired_path);
        if let Err(e) = sqlx::query(sqlx::AssertSqlSafe(format!("VACUUM INTO {}", repaired_sql)))
            .execute(&src_pool)
            .await
        {
            log::error!("DB repair: VACUUM INTO failed: {}", e);
            src_pool.close().await;
            let _ = std::fs::remove_file(&repaired_path);
            return false;
        }
        src_pool.close().await;

        let repaired_opts = sqlx::sqlite::SqliteConnectOptions::new().filename(&repaired_path);
        let repaired_pool = match sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(repaired_opts)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                log::error!("DB repair: cannot open repaired DB: {}", e);
                let _ = std::fs::remove_file(&repaired_path);
                return false;
            }
        };
        let repaired_check: Result<String, _> = sqlx::query_scalar("PRAGMA integrity_check(1)")
            .fetch_one(&repaired_pool)
            .await;
        repaired_pool.close().await;
        match repaired_check {
            Ok(ref s) if s == "ok" => {}
            Ok(s) => {
                log::error!("DB repair: repaired DB failed integrity_check: {}", s);
                let _ = std::fs::remove_file(&repaired_path);
                return false;
            }
            Err(e) => {
                log::error!("DB repair: repaired DB integrity_check error: {}", e);
                let _ = std::fs::remove_file(&repaired_path);
                return false;
            }
        }

        // Swap files
        if let Err(e) = std::fs::rename(db_path, &backup_path) {
            log::error!("DB repair: cannot backup corrupt file: {}", e);
            let _ = std::fs::remove_file(&repaired_path);
            return false;
        }
        backup_related_db_file(&format!("{}-wal", db_path), &format!("{}-wal", backup_path));
        backup_related_db_file(&format!("{}-shm", db_path), &format!("{}-shm", backup_path));

        // Remove stale WAL/SHM
        let _ = std::fs::remove_file(format!("{}-wal", db_path));
        let _ = std::fs::remove_file(format!("{}-shm", db_path));

        if let Err(e) = std::fs::rename(&repaired_path, db_path) {
            log::error!("DB repair: cannot replace DB: {}", e);
            // Restore backup
            let _ = std::fs::rename(&backup_path, db_path);
            backup_related_db_file(&format!("{}-wal", backup_path), &format!("{}-wal", db_path));
            backup_related_db_file(&format!("{}-shm", backup_path), &format!("{}-shm", db_path));
            return false;
        }

        log::info!(
            "DB repair: success! Corrupt backup saved to: {}",
            backup_path
        );
        log::info!("DB repair: repaired database passed integrity_check.");
        true
    }

    async fn get_schema_version(&self) -> i64 {
        // Create version table if not exists
        let _ = sqlx::query("CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL)")
            .execute(&self.pool)
            .await;
        sqlx::query_scalar::<_, i64>("SELECT COALESCE(MAX(version), 0) FROM schema_version")
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0)
    }

    async fn set_schema_version(&self, version: i64) {
        if let Err(e) = sqlx::query("DELETE FROM schema_version")
            .execute(&self.pool)
            .await
        {
            log::error!("Failed to clear schema_version table: {}", e);
        }
        if let Err(e) = sqlx::query("INSERT INTO schema_version (version) VALUES (?)")
            .bind(version)
            .execute(&self.pool)
            .await
        {
            log::error!("Failed to set schema_version to {}: {}", version, e);
        }
    }

    pub async fn migrate(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS folders (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                icon TEXT,
                color TEXT,
                is_system INTEGER DEFAULT 0,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )
        "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS clips (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                uuid TEXT NOT NULL UNIQUE,
                clip_type TEXT NOT NULL,
                content BLOB NOT NULL,
                text_preview TEXT,
                content_hash TEXT NOT NULL,
                folder_id INTEGER REFERENCES folders(id),
                is_deleted INTEGER DEFAULT 0,
                source_app TEXT,
                source_icon TEXT,
                metadata TEXT,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                last_accessed DATETIME DEFAULT CURRENT_TIMESTAMP
            )
        "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_clips_hash ON clips(content_hash);
        "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_clips_folder ON clips(folder_id);
        "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_clips_created ON clips(created_at);
        "#,
        )
        .execute(&self.pool)
        .await?;

        // idx_clips_deleted_created removed in migration v4 — soft-delete no longer used

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )
        "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS ignored_apps (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                app_name TEXT NOT NULL UNIQUE
            )
        "#,
        )
        .execute(&self.pool)
        .await?;

        // === Version-tracked migrations ===
        let version = self.get_schema_version().await;

        if version < 1 {
            let _ =
                sqlx::query("ALTER TABLE clips ADD COLUMN last_pasted_at DATETIME DEFAULT NULL")
                    .execute(&self.pool)
                    .await;
            let _ = sqlx::query("ALTER TABLE folders ADD COLUMN position INTEGER DEFAULT 0")
                .execute(&self.pool)
                .await;
            let _ = sqlx::query("ALTER TABLE clips ADD COLUMN is_pinned INTEGER DEFAULT 0")
                .execute(&self.pool)
                .await;
            self.set_schema_version(1).await;
            log::info!("DB: Applied migration v1 (last_pasted_at, position, is_pinned)");
        }

        if version < 2 {
            let _ = sqlx::query("ALTER TABLE clips ADD COLUMN subtype TEXT DEFAULT NULL")
                .execute(&self.pool)
                .await;
            let _ = sqlx::query("ALTER TABLE clips ADD COLUMN note TEXT DEFAULT NULL")
                .execute(&self.pool)
                .await;
            let _ = sqlx::query("ALTER TABLE clips ADD COLUMN paste_count INTEGER DEFAULT 0")
                .execute(&self.pool)
                .await;
            self.set_schema_version(2).await;
            log::info!("DB: Applied migration v2 (subtype, note, paste_count)");
        }

        if version < 3 {
            let _ =
                sqlx::query("CREATE UNIQUE INDEX IF NOT EXISTS idx_folders_name ON folders(name)")
                    .execute(&self.pool)
                    .await;
            self.set_schema_version(3).await;
            log::info!("DB: Applied migration v3 (unique folder names)");
        }

        if version < 4 {
            // Drop unused index — soft-delete no longer used, all deletes are hard deletes
            let _ = sqlx::query("DROP INDEX IF EXISTS idx_clips_deleted_created")
                .execute(&self.pool)
                .await;
            // Final cleanup of any remaining soft-deleted rows
            let cleaned: u64 = sqlx::query("DELETE FROM clips WHERE is_deleted = 1")
                .execute(&self.pool)
                .await
                .map(|r| r.rows_affected())
                .unwrap_or(0);
            if cleaned > 0 {
                log::info!("DB: Final purge of {} legacy soft-deleted clips", cleaned);
            }
            self.set_schema_version(4).await;
            log::info!("DB: Applied migration v4 (drop unused is_deleted index)");
        }

        if version < 5 {
            // Covering index for common query pattern: folder listing sorted by created_at
            let _ = sqlx::query("CREATE INDEX IF NOT EXISTS idx_clips_folder_created ON clips(folder_id, created_at DESC)")
                .execute(&self.pool).await;
            // Add is_sensitive column for sensitive content detection
            let _ = sqlx::query("ALTER TABLE clips ADD COLUMN is_sensitive INTEGER DEFAULT 0")
                .execute(&self.pool)
                .await;
            self.set_schema_version(5).await;
            log::info!("DB: Applied migration v5 (covering index, is_sensitive column)");
        }

        if version < 6 {
            // Create app_icons lookup table — deduplicate source_icon (one per app instead of per clip)
            let _ = sqlx::query("CREATE TABLE IF NOT EXISTS app_icons (app_name TEXT PRIMARY KEY, icon TEXT NOT NULL)")
                .execute(&self.pool).await;
            // Populate from existing clips (one icon per app)
            let migrated: u64 = sqlx::query(
                "INSERT OR IGNORE INTO app_icons (app_name, icon)
                 SELECT source_app, source_icon FROM clips
                 WHERE source_app IS NOT NULL AND source_icon IS NOT NULL AND source_icon != ''
                 GROUP BY source_app",
            )
            .execute(&self.pool)
            .await
            .map(|r| r.rows_affected())
            .unwrap_or(0);
            // Clear duplicate icons from clips (now served from app_icons cache)
            let cleared: u64 = sqlx::query("UPDATE clips SET source_icon = NULL WHERE source_app IN (SELECT app_name FROM app_icons)")
                .execute(&self.pool).await.map(|r| r.rows_affected()).unwrap_or(0);
            self.set_schema_version(6).await;
            log::info!(
                "DB: Applied migration v6 (app_icons: {} apps migrated, {} clip icons cleared)",
                migrated,
                cleared
            );
        }

        if version < 7 {
            // --- Sync support: updated_at tracking, folder UUIDs, sync metadata ---

            // Add updated_at to clips (tracks last mutation for sync delta detection)
            let _ = sqlx::query("ALTER TABLE clips ADD COLUMN updated_at DATETIME DEFAULT NULL")
                .execute(&self.pool)
                .await;
            // Backfill: set updated_at = created_at for existing clips
            let _ =
                sqlx::query("UPDATE clips SET updated_at = created_at WHERE updated_at IS NULL")
                    .execute(&self.pool)
                    .await;

            // Add uuid + updated_at to folders (folders previously had no UUID)
            let _ = sqlx::query("ALTER TABLE folders ADD COLUMN uuid TEXT DEFAULT NULL")
                .execute(&self.pool)
                .await;
            let _ = sqlx::query("ALTER TABLE folders ADD COLUMN updated_at DATETIME DEFAULT NULL")
                .execute(&self.pool)
                .await;
            // Generate UUIDs for existing folders
            let folder_ids: Vec<(i64,)> =
                sqlx::query_as("SELECT id FROM folders WHERE uuid IS NULL")
                    .fetch_all(&self.pool)
                    .await
                    .unwrap_or_default();
            for (fid,) in &folder_ids {
                let uuid = uuid::Uuid::new_v4().to_string();
                let _ = sqlx::query(
                    "UPDATE folders SET uuid = ?, updated_at = created_at WHERE id = ?",
                )
                .bind(&uuid)
                .bind(fid)
                .execute(&self.pool)
                .await;
            }
            // Unique index on folder uuid
            let _ =
                sqlx::query("CREATE UNIQUE INDEX IF NOT EXISTS idx_folders_uuid ON folders(uuid)")
                    .execute(&self.pool)
                    .await;

            // Sync metadata key-value store (device_id, last_sync_at, encryption_salt, etc.)
            let _ = sqlx::query(
                "CREATE TABLE IF NOT EXISTS sync_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
            )
            .execute(&self.pool)
            .await;

            // Deletion tombstones — propagate deletes to other devices
            let _ = sqlx::query(
                "CREATE TABLE IF NOT EXISTS sync_tombstones (
                    uuid TEXT PRIMARY KEY,
                    entity_type TEXT NOT NULL,
                    deleted_at DATETIME DEFAULT CURRENT_TIMESTAMP
                )",
            )
            .execute(&self.pool)
            .await;

            // Indexes for efficient sync queries (find what changed since last sync)
            let _ =
                sqlx::query("CREATE INDEX IF NOT EXISTS idx_clips_updated ON clips(updated_at)")
                    .execute(&self.pool)
                    .await;
            let _ = sqlx::query(
                "CREATE INDEX IF NOT EXISTS idx_folders_updated ON folders(updated_at)",
            )
            .execute(&self.pool)
            .await;

            // Generate device_id for this installation
            let device_id = uuid::Uuid::new_v4().to_string();
            let _ =
                sqlx::query("INSERT OR IGNORE INTO sync_meta (key, value) VALUES ('device_id', ?)")
                    .bind(&device_id)
                    .execute(&self.pool)
                    .await;

            self.set_schema_version(7).await;
            log::info!("DB: Applied migration v7 (sync: updated_at, folder UUIDs, sync_meta, tombstones, device_id={})", device_id);
        }

        if version < 8 {
            // --- Scratchpad: persistent notes/snippets (not clips) ---
            sqlx::query(
                r#"
                CREATE TABLE IF NOT EXISTS scratchpads (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    uuid TEXT NOT NULL UNIQUE,
                    content TEXT NOT NULL DEFAULT '',
                    position INTEGER DEFAULT 0,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP
                )
            "#,
            )
            .execute(&self.pool)
            .await?;

            sqlx::query(
                "CREATE INDEX IF NOT EXISTS idx_scratchpads_updated ON scratchpads(updated_at)",
            )
            .execute(&self.pool)
            .await?;

            self.set_schema_version(8).await;
            log::info!("DB: Applied migration v8 (scratchpads table)");
        }

        if version < 9 {
            let _ =
                sqlx::query("ALTER TABLE scratchpads ADD COLUMN title TEXT NOT NULL DEFAULT ''")
                    .execute(&self.pool)
                    .await;
            self.set_schema_version(9).await;
            log::info!("DB: Applied migration v9 (scratchpad title column)");
        }

        if version < 10 {
            let _ = sqlx::query("ALTER TABLE scratchpads ADD COLUMN fields_json TEXT DEFAULT NULL")
                .execute(&self.pool)
                .await;
            self.set_schema_version(10).await;
            log::info!("DB: Applied migration v10 (scratchpad fields_json)");
        }

        if version < 11 {
            let _ = sqlx::query("ALTER TABLE scratchpads ADD COLUMN is_pinned INTEGER DEFAULT 0")
                .execute(&self.pool)
                .await;
            self.set_schema_version(11).await;
            log::info!("DB: Applied migration v11 (scratchpad is_pinned)");
        }

        if version < 12 {
            let _ = sqlx::query("ALTER TABLE scratchpads ADD COLUMN color TEXT DEFAULT NULL")
                .execute(&self.pool)
                .await;
            self.set_schema_version(12).await;
            log::info!("DB: Applied migration v12 (scratchpad color)");
        }

        if version < 13 {
            // Drop the unused fields_json column (template feature was never wired up).
            // SQLite supports DROP COLUMN since 3.35 (2021); modern bundled sqlx is newer.
            let drop_result = sqlx::query("ALTER TABLE scratchpads DROP COLUMN fields_json")
                .execute(&self.pool)
                .await;
            match drop_result {
                Ok(_) => log::info!("DB: Applied migration v13 (drop scratchpads.fields_json)"),
                Err(e) => log::warn!("DB: migration v13 drop column failed (non-fatal): {}", e),
            }
            self.set_schema_version(13).await;
        }

        if version < 14 {
            match self.setup_search_fts().await {
                Ok(_) => {
                    self.set_schema_version(14).await;
                    log::info!("DB: Applied migration v14 (FTS search index)");
                }
                Err(e) => {
                    log::warn!(
                        "DB: FTS search index unavailable, cache search will be used: {}",
                        e
                    );
                }
            }
        }

        // === Migrate image blobs to disk ===
        // Images previously stored as BLOBs in content column are now stored as files.
        // content column will hold just the filename (e.g. "abc123.png").
        self.migrate_images_to_disk().await;

        // === Generate thumbnails for existing images that lack them ===
        self.generate_missing_thumbnails().await;

        // Rebuild text_preview for existing clips that have short previews (< 500 chars)
        // This upgrades old 200-char previews to 2000-char previews
        let upgraded: u64 = sqlx::query(
            r#"
            UPDATE clips SET text_preview = SUBSTR(CAST(content AS TEXT), 1, 2000)
            WHERE clip_type != 'image' AND LENGTH(text_preview) < 500
            AND LENGTH(CAST(content AS TEXT)) > LENGTH(text_preview)
        "#,
        )
        .execute(&self.pool)
        .await
        .map(|r| r.rows_affected())
        .unwrap_or(0);
        if upgraded > 0 {
            log::info!(
                "DB: Upgraded text_preview for {} clips (200 → 2000 chars)",
                upgraded
            );
        }

        Ok(())
    }

    async fn setup_search_fts(&self) -> Result<(), sqlx::Error> {
        // Some databases that went through an early FTS version kept the index's
        // backing tables without the index itself, and creating it then fails for
        // good. They hold derived data only, so drop them and rebuild.
        let index_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'clips_fts')",
        )
        .fetch_one(&self.pool)
        .await?;
        if !index_exists {
            for sql in [
                "DROP TABLE IF EXISTS clips_fts_data",
                "DROP TABLE IF EXISTS clips_fts_idx",
                "DROP TABLE IF EXISTS clips_fts_content",
                "DROP TABLE IF EXISTS clips_fts_docsize",
                "DROP TABLE IF EXISTS clips_fts_config",
            ] {
                sqlx::query(sql).execute(&self.pool).await?;
            }
        }

        sqlx::query(
            "CREATE VIRTUAL TABLE IF NOT EXISTS clips_fts USING fts5(uuid UNINDEXED, text_preview, note)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query("DELETE FROM clips_fts")
            .execute(&self.pool)
            .await?;
        sqlx::query(
            "INSERT INTO clips_fts(rowid, uuid, text_preview, note)
             SELECT id, uuid, COALESCE(text_preview, ''), COALESCE(note, '') FROM clips",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TRIGGER IF NOT EXISTS clips_fts_ai AFTER INSERT ON clips BEGIN
                INSERT INTO clips_fts(rowid, uuid, text_preview, note)
                VALUES (new.id, new.uuid, COALESCE(new.text_preview, ''), COALESCE(new.note, ''));
             END",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TRIGGER IF NOT EXISTS clips_fts_ad AFTER DELETE ON clips BEGIN
                DELETE FROM clips_fts WHERE rowid = old.id;
             END",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TRIGGER IF NOT EXISTS clips_fts_au AFTER UPDATE OF uuid, text_preview, note ON clips BEGIN
                DELETE FROM clips_fts WHERE rowid = old.id;
                INSERT INTO clips_fts(rowid, uuid, text_preview, note)
                VALUES (new.id, new.uuid, COALESCE(new.text_preview, ''), COALESCE(new.note, ''));
             END",
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Returns the full path for an image filename
    pub fn image_path(&self, filename: &str) -> PathBuf {
        self.images_dir.join(filename)
    }

    /// Remove an image file and its thumbnail from disk.
    /// `filename` is the DB content value, e.g. "abc123.png".
    pub fn remove_image_and_thumb(&self, filename: &str) {
        let path = self.images_dir.join(filename);
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        // Thumbnail: {hash}_thumb.jpg
        let hash = filename.trim_end_matches(".png");
        let thumb = self.images_dir.join(format!("{}_thumb.jpg", hash));
        if thumb.exists() {
            let _ = std::fs::remove_file(&thumb);
        }
    }

    fn image_file_total_size(&self, filename: &str) -> u64 {
        let image_size = std::fs::metadata(self.images_dir.join(filename))
            .map(|m| m.len())
            .unwrap_or(0);
        let hash = filename.trim_end_matches(".png");
        let thumb_size = std::fs::metadata(self.images_dir.join(format!("{}_thumb.jpg", hash)))
            .map(|m| m.len())
            .unwrap_or(0);
        image_size + thumb_size
    }

    /// Enforce max_items setting — delete oldest non-folder clips exceeding the limit.
    /// Uses a transaction to atomically count + collect image filenames + delete.
    /// Image files are cleaned up after the transaction commits.
    pub async fn enforce_max_items(&self) {
        // Only enforce if user explicitly set max_items in settings
        let max_items: Option<i64> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'max_items'")
                .fetch_optional(&self.pool)
                .await
                .unwrap_or(None)
                .and_then(|v: String| v.parse().ok());

        let max_items = match max_items {
            Some(v) if v > 0 => v,
            _ => return, // No limit set — unlimited history
        };

        let mut tx = match self.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                log::error!("enforce_max_items: failed to begin tx: {}", e);
                return;
            }
        };

        // Count only unprotected clips (not in folder, not pinned)
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM clips WHERE folder_id IS NULL AND is_pinned = 0",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap_or(0);

        if count <= max_items {
            let _ = tx.commit().await;
            return;
        }

        let excess = count - max_items;
        log::info!(
            "DB: Trimming {} clips exceeding max_items={}",
            excess,
            max_items
        );

        // Collect uuids + image filenames of the rows we're about to delete.
        // Must match the same ORDER BY as the DELETE to identify the right rows.
        let doomed: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT uuid, clip_type, content FROM clips
             WHERE folder_id IS NULL AND is_pinned = 0
             ORDER BY created_at ASC LIMIT ?",
        )
        .bind(excess)
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default();

        // Delete oldest unprotected clips (folder + pinned items are safe)
        if let Err(e) = sqlx::query(
            "DELETE FROM clips WHERE id IN (
                SELECT id FROM clips WHERE folder_id IS NULL AND is_pinned = 0
                ORDER BY created_at ASC LIMIT ?
            )",
        )
        .bind(excess)
        .execute(&mut *tx)
        .await
        {
            log::error!("Failed to trim excess clips: {}", e);
            let _ = tx.rollback().await;
            return;
        }

        if let Err(e) = tx.commit().await {
            log::error!("enforce_max_items: commit failed: {}", e);
            return;
        }

        // Clean up image files + thumbnails, drop from search cache per-uuid.
        for (uuid, clip_type, content) in &doomed {
            if clip_type == "image" {
                let filename = String::from_utf8_lossy(content).into_owned();
                self.remove_image_and_thumb(&filename);
            }
            crate::clipboard::remove_from_search_cache(uuid);
        }
    }

    /// Delete clips older than auto_delete_days (only unprotected: not in folder, not pinned).
    /// Uses a transaction to atomically collect + delete.
    pub async fn enforce_auto_delete(&self) {
        let days: Option<i64> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'auto_delete_days'")
                .fetch_optional(&self.pool)
                .await
                .unwrap_or(None)
                .and_then(|v: String| v.parse().ok());

        let days = match days {
            Some(v) if v > 0 => v,
            _ => return, // 0 or not set = disabled
        };

        let mut tx = match self.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                log::error!("enforce_auto_delete: failed to begin tx: {}", e);
                return;
            }
        };

        // Collect uuids + image filenames before deleting (within same transaction)
        let doomed: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT uuid, clip_type, content FROM clips
             WHERE folder_id IS NULL AND is_pinned = 0
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default();

        let result = sqlx::query(
            "DELETE FROM clips WHERE folder_id IS NULL AND is_pinned = 0
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .execute(&mut *tx)
        .await;

        match result {
            Ok(r) if r.rows_affected() > 0 => {
                if let Err(e) = tx.commit().await {
                    log::error!("enforce_auto_delete: commit failed: {}", e);
                    return;
                }
                log::info!(
                    "DB: Auto-deleted {} clips older than {} days",
                    r.rows_affected(),
                    days
                );
                for (uuid, clip_type, content) in &doomed {
                    if clip_type == "image" {
                        let filename = String::from_utf8_lossy(content).into_owned();
                        self.remove_image_and_thumb(&filename);
                    }
                    crate::clipboard::remove_from_search_cache(uuid);
                }
            }
            Ok(_) => {
                let _ = tx.commit().await;
            }
            Err(e) => {
                log::error!("enforce_auto_delete failed: {}", e);
                let _ = tx.rollback().await;
            }
        }
    }

    /// Delete image clips older than `days` (only unprotected: not in folder, not pinned).
    /// Returns the number of removed image clips.
    pub async fn delete_old_image_clips(&self, days: i64) -> u64 {
        if days <= 0 {
            return 0;
        }

        let mut tx = match self.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                log::error!("delete_old_image_clips: failed to begin tx: {}", e);
                return 0;
            }
        };

        let doomed: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT uuid, content FROM clips
             WHERE clip_type = 'image'
             AND folder_id IS NULL AND is_pinned = 0
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default();

        if doomed.is_empty() {
            let _ = tx.commit().await;
            return 0;
        }

        let result = sqlx::query(
            "DELETE FROM clips
             WHERE clip_type = 'image'
             AND folder_id IS NULL AND is_pinned = 0
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .execute(&mut *tx)
        .await;

        let removed = match result {
            Ok(r) => r.rows_affected(),
            Err(e) => {
                log::error!("delete_old_image_clips failed: {}", e);
                let _ = tx.rollback().await;
                return 0;
            }
        };

        if let Err(e) = tx.commit().await {
            log::error!("delete_old_image_clips: commit failed: {}", e);
            return 0;
        }

        for (uuid, content) in &doomed {
            let filename = String::from_utf8_lossy(content).into_owned();
            self.remove_image_and_thumb(&filename);
            crate::clipboard::remove_from_search_cache(uuid);
        }

        if removed > 0 {
            log::info!(
                "DB: Deleted {} image clips older than {} days",
                removed,
                days
            );
        }

        removed
    }

    /// Preview what delete_old_image_clips would remove without changing data.
    pub async fn preview_old_image_cleanup(&self, days: i64) -> ImageCleanupPreview {
        let days = days.clamp(1, 3650);
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT CAST(content AS TEXT), CAST(created_at AS TEXT) FROM clips
             WHERE clip_type = 'image'
             AND folder_id IS NULL AND is_pinned = 0
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();

        let protected_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM clips
             WHERE clip_type = 'image'
             AND (folder_id IS NOT NULL OR is_pinned = 1)
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);

        let mut filenames = std::collections::HashSet::new();
        let mut oldest_created_at: Option<String> = None;
        let mut newest_created_at: Option<String> = None;
        for (filename, created_at) in &rows {
            filenames.insert(filename.clone());
            if oldest_created_at
                .as_ref()
                .map(|oldest| created_at < oldest)
                .unwrap_or(true)
            {
                oldest_created_at = Some(created_at.clone());
            }
            if newest_created_at
                .as_ref()
                .map(|newest| created_at > newest)
                .unwrap_or(true)
            {
                newest_created_at = Some(created_at.clone());
            }
        }

        let bytes = filenames
            .iter()
            .map(|filename| self.image_file_total_size(filename))
            .sum();

        ImageCleanupPreview {
            days,
            count: rows.len() as i64,
            bytes,
            protected_count,
            oldest_created_at,
            newest_created_at,
        }
    }

    /// Delete non-image clips older than `days` (only unprotected: not in folder, not pinned).
    /// Image clips have a separate cleanup path because they also own files on disk.
    pub async fn delete_old_clips(&self, days: i64) -> u64 {
        if days <= 0 {
            return 0;
        }

        let mut tx = match self.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                log::error!("delete_old_clips: failed to begin tx: {}", e);
                return 0;
            }
        };

        let doomed: Vec<String> = sqlx::query_scalar(
            "SELECT uuid FROM clips
             WHERE clip_type != 'image'
             AND folder_id IS NULL AND is_pinned = 0
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .fetch_all(&mut *tx)
        .await
        .unwrap_or_default();

        if doomed.is_empty() {
            let _ = tx.commit().await;
            return 0;
        }

        let result = sqlx::query(
            "DELETE FROM clips
             WHERE clip_type != 'image'
             AND folder_id IS NULL AND is_pinned = 0
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .execute(&mut *tx)
        .await;

        let removed = match result {
            Ok(r) => r.rows_affected(),
            Err(e) => {
                log::error!("delete_old_clips failed: {}", e);
                let _ = tx.rollback().await;
                return 0;
            }
        };

        if let Err(e) = tx.commit().await {
            log::error!("delete_old_clips: commit failed: {}", e);
            return 0;
        }

        for uuid in &doomed {
            crate::clipboard::remove_from_search_cache(uuid);
        }

        if removed > 0 {
            let _ = sqlx::query("PRAGMA optimize").execute(&self.pool).await;
            log::info!("DB: Deleted {} clips older than {} days", removed, days);
        }

        removed
    }

    /// Preview what delete_old_clips would remove without changing data.
    pub async fn preview_old_clip_cleanup(&self, days: i64) -> ClipCleanupPreview {
        let days = days.clamp(1, 3650);
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT COALESCE(LENGTH(content), 0), CAST(created_at AS TEXT) FROM clips
             WHERE clip_type != 'image'
             AND folder_id IS NULL AND is_pinned = 0
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();

        let protected_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM clips
             WHERE clip_type != 'image'
             AND (folder_id IS NOT NULL OR is_pinned = 1)
             AND created_at < datetime('now', '-' || ? || ' days')",
        )
        .bind(days)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);

        let mut bytes = 0u64;
        let mut oldest_created_at: Option<String> = None;
        let mut newest_created_at: Option<String> = None;
        for (size, created_at) in &rows {
            bytes = bytes.saturating_add((*size).max(0) as u64);
            if oldest_created_at
                .as_ref()
                .map(|oldest| created_at < oldest)
                .unwrap_or(true)
            {
                oldest_created_at = Some(created_at.clone());
            }
            if newest_created_at
                .as_ref()
                .map(|newest| created_at > newest)
                .unwrap_or(true)
            {
                newest_created_at = Some(created_at.clone());
            }
        }

        ClipCleanupPreview {
            days,
            count: rows.len() as i64,
            bytes,
            protected_count,
            oldest_created_at,
            newest_created_at,
        }
    }

    /// Enforce image_auto_delete + image_delete_days settings.
    pub async fn enforce_image_auto_delete(&self) {
        let enabled = sqlx::query_scalar::<_, String>(
            "SELECT value FROM settings WHERE key = 'image_auto_delete'",
        )
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten()
        .map(|value| value == "true")
        .unwrap_or(false);

        if !enabled {
            return;
        }

        let days: Option<i64> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'image_delete_days'")
                .fetch_optional(&self.pool)
                .await
                .unwrap_or(None)
                .and_then(|v: String| v.parse().ok());

        if let Some(days) = days.filter(|days| *days > 0) {
            self.delete_old_image_clips(days).await;
        }
    }

    /// Clean up orphan image files (files in images/ that have no matching clip)
    pub async fn cleanup_orphan_images(&self) {
        let entries = match std::fs::read_dir(&self.images_dir) {
            Ok(e) => e,
            Err(_) => return,
        };

        // Load all image filenames from DB in one query
        let db_files: std::collections::HashSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT CAST(content AS TEXT) FROM clips WHERE clip_type = 'image'",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();

        let mut orphans = 0u64;
        for entry in entries.flatten() {
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if !file_type.is_file() {
                continue;
            }

            let filename = entry.file_name().to_string_lossy().to_string();
            if !is_managed_image_file(&filename) {
                continue;
            }

            // Thumbnails ({hash}_thumb.jpg) are not orphans if their original exists in DB
            if filename.ends_with("_thumb.jpg") {
                let base = filename.trim_end_matches("_thumb.jpg");
                let original = format!("{}.png", base);
                if !db_files.contains(&original) && self.quarantine_orphan_image(&entry.path()) {
                    orphans += 1;
                }
                continue;
            }
            if !db_files.contains(&filename) && self.quarantine_orphan_image(&entry.path()) {
                orphans += 1;
            }
        }

        if orphans > 0 {
            log::info!("DB: Quarantined {} orphan image files", orphans);
        }
    }

    /// Remove image clips whose file has been manually deleted from disk.
    pub async fn cleanup_missing_image_clips(&self) {
        let clips: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, CAST(content AS TEXT) FROM clips WHERE clip_type = 'image'")
                .fetch_all(&self.pool)
                .await
                .unwrap_or_default();

        let mut missing = Vec::new();
        for (id, filename) in &clips {
            let path = self.images_dir.join(filename);
            if !path.exists() {
                missing.push(*id);
            }
        }

        if missing.is_empty() {
            return;
        }

        let delete_missing = std::env::var("CLIPPASTE_DELETE_MISSING_IMAGE_CLIPS")
            .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false);

        if !delete_missing {
            log::warn!(
                "DB: Found {} image clips with missing files; leaving rows intact",
                missing.len()
            );
            return;
        }

        let mut removed = 0u64;
        for id in &missing {
            let _ = sqlx::query("DELETE FROM clips WHERE id = ?")
                .bind(id)
                .execute(&self.pool)
                .await;
            removed += 1;
        }

        if removed > 0 {
            log::warn!("DB: Removed {} image clips with missing files", removed);
        }
    }

    fn quarantine_orphan_image(&self, path: &Path) -> bool {
        let quarantine_dir = self
            .images_dir
            .join(".cleanup_quarantine")
            .join(chrono::Local::now().format("%Y%m%d%H%M%S").to_string());
        if std::fs::create_dir_all(&quarantine_dir).is_err() {
            return false;
        }

        let Some(file_name) = path.file_name() else {
            return false;
        };
        let target = quarantine_dir.join(file_name);
        std::fs::rename(path, &target).is_ok()
    }

    /// Migrate existing image BLOBs from the database to disk files.
    /// After migration, the `content` column holds just the filename.
    async fn migrate_images_to_disk(&self) {
        // Find image clips whose content is larger than a filename would be (> 260 bytes = raw BLOB)
        let rows: Vec<(i64, Vec<u8>, String)> = sqlx::query_as(
            "SELECT id, content, content_hash FROM clips WHERE clip_type = 'image' AND LENGTH(content) > 260"
        ).fetch_all(&self.pool).await.unwrap_or_default();

        if rows.is_empty() {
            return;
        }

        log::info!("DB: Migrating {} image BLOBs to disk...", rows.len());
        let mut migrated = 0u64;

        for (id, blob, hash) in &rows {
            let filename = format!("{}.png", hash);
            let file_path = self.images_dir.join(&filename);

            // Write blob to file (skip if already exists)
            if !file_path.exists() {
                if let Err(e) = std::fs::write(&file_path, blob) {
                    log::error!("DB: Failed to write image file {:?}: {}", file_path, e);
                    continue;
                }
            }

            // Update DB: replace blob with just the filename
            if let Err(e) = sqlx::query("UPDATE clips SET content = ? WHERE id = ?")
                .bind(filename.as_bytes())
                .bind(id)
                .execute(&self.pool)
                .await
            {
                log::error!(
                    "DB: Failed to update clip {} after image migration: {}",
                    id,
                    e
                );
                continue;
            }
            migrated += 1;
        }

        log::info!("DB: Migrated {} image BLOBs to disk.", migrated);

        // VACUUM to reclaim disk space after removing large BLOBs
        log::info!("DB: Running VACUUM to reclaim space...");
        if let Err(e) = sqlx::query("VACUUM").execute(&self.pool).await {
            log::warn!("DB: VACUUM failed (non-fatal): {}", e);
        } else {
            log::info!("DB: VACUUM complete.");
        }
    }

    /// Re-scan all text clips and update subtype based on current detection rules.
    /// Groups clips by detected subtype and batch-updates each group.
    /// Returns (rows_updated, total_scanned).
    pub async fn rescan_subtypes(&self) -> (u64, usize) {
        let rows: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, text_preview FROM clips WHERE clip_type = 'text'")
                .fetch_all(&self.pool)
                .await
                .unwrap_or_default();

        let total = rows.len();

        // Group IDs by their detected subtype
        let mut by_subtype: std::collections::HashMap<Option<String>, Vec<i64>> =
            std::collections::HashMap::new();
        for (id, preview) in &rows {
            let subtype = crate::clipboard::detect_subtype(preview);
            by_subtype.entry(subtype).or_default().push(*id);
        }

        let mut updated = 0u64;
        const BATCH_SIZE: usize = 500;

        for (subtype, ids) in &by_subtype {
            for chunk in ids.chunks(BATCH_SIZE) {
                let placeholders: String = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "UPDATE clips SET subtype = ? WHERE COALESCE(subtype, '') != COALESCE(?, '') AND id IN ({})",
                    placeholders
                );
                let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(subtype)
                    .bind(subtype);
                for id in chunk {
                    query = query.bind(id);
                }
                if let Ok(r) = query.execute(&self.pool).await {
                    updated += r.rows_affected();
                }
            }
        }

        if updated > 0 {
            log::info!("RESCAN: Updated subtype on {} clips", updated);
        }
        (updated, total)
    }

    /// Generate JPEG thumbnails for existing images that don't have one yet.
    async fn generate_missing_thumbnails(&self) {
        let entries = match std::fs::read_dir(&self.images_dir) {
            Ok(e) => e,
            Err(_) => return,
        };

        let mut generated = 0u64;
        for entry in entries.flatten() {
            let filename = entry.file_name().to_string_lossy().to_string();
            // Only process original PNGs, skip thumbnails
            if !filename.ends_with(".png") || filename.contains("_thumb") {
                continue;
            }

            let hash = filename.trim_end_matches(".png");
            let thumb_filename = format!("{}_thumb.jpg", hash);
            let thumb_path = self.images_dir.join(&thumb_filename);
            if thumb_path.exists() {
                continue;
            }

            // Read original and generate thumbnail
            if let Ok(bytes) = std::fs::read(entry.path()) {
                if let Some(thumb_bytes) = crate::clipboard::generate_thumbnail(&bytes) {
                    if std::fs::write(&thumb_path, &thumb_bytes).is_ok() {
                        generated += 1;
                    }
                }
            }
        }

        if generated > 0 {
            log::info!("DB: Generated {} missing thumbnails", generated);
        }
    }

    pub async fn add_ignored_app(&self, app_name: &str) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT OR IGNORE INTO ignored_apps (app_name) VALUES (?)")
            .bind(app_name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn remove_ignored_app(&self, app_name: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM ignored_apps WHERE app_name = ?")
            .bind(app_name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_ignored_apps(&self) -> Result<Vec<String>, sqlx::Error> {
        let apps =
            sqlx::query_scalar::<_, String>("SELECT app_name FROM ignored_apps ORDER BY app_name")
                .fetch_all(&self.pool)
                .await?;
        log::info!("DB: Ignored apps: {:?}", apps);
        Ok(apps)
    }

    pub async fn is_app_ignored(&self, app_name: &str) -> Result<bool, sqlx::Error> {
        // Match input AND its `.exe`-stripped form vs both stored values and their
        // `.exe`-stripped forms — so a user can list "TslGame" or "TslGame.exe" and
        // it matches a foreground exe of "TslGame.exe" either way.
        let stripped = app_name
            .strip_suffix(".exe")
            .or_else(|| app_name.strip_suffix(".EXE"))
            .unwrap_or(app_name);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM ignored_apps \
             WHERE LOWER(app_name) = LOWER(?1) \
                OR LOWER(app_name) = LOWER(?2) \
                OR LOWER(REPLACE(REPLACE(app_name, '.exe', ''), '.EXE', '')) = LOWER(?2)",
        )
        .bind(app_name)
        .bind(stripped)
        .fetch_one(&self.pool)
        .await?;
        Ok(count > 0)
    }

    pub async fn get_setting(&self, key: &str) -> Result<Option<String>, sqlx::Error> {
        let value = sqlx::query_scalar(
            r#"
            SELECT value FROM settings WHERE key = ?
        "#,
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;

        Ok(value)
    }
}

#[cfg(test)]
mod search_index_tests {
    use super::*;

    #[tokio::test]
    async fn leftover_index_tables_do_not_block_the_search_index() {
        let dir = std::env::temp_dir().join(format!("clippaste_fts_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::new(dir.join("test.db").to_str().unwrap(), &dir).await;
        db.migrate().await.unwrap();

        // The state seen in the wild: backing tables present, index and triggers
        // gone, schema still one version behind, clips already recorded.
        for sql in [
            "DROP TRIGGER clips_fts_ai",
            "DROP TRIGGER clips_fts_ad",
            "DROP TRIGGER clips_fts_au",
            "DROP TABLE clips_fts",
            "CREATE TABLE clips_fts_data (id INTEGER PRIMARY KEY, block BLOB)",
            "CREATE TABLE clips_fts_config (k PRIMARY KEY, v) WITHOUT ROWID",
            "INSERT INTO clips (uuid, clip_type, content, text_preview, content_hash)
             VALUES ('a', 'text', 'docker ps', 'docker ps', 'h')",
        ] {
            sqlx::query(sql).execute(&db.pool).await.unwrap();
        }
        db.set_schema_version(13).await;

        db.migrate().await.unwrap();

        let hits: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM clips_fts WHERE clips_fts MATCH 'docker'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(hits, 1);
        assert_eq!(db.get_schema_version().await, 14);

        db.pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
