use super::drive::DriveClient;
use super::error::SyncError;
use super::models::*;
use crate::database::Database;

const STATE_FILE: &str = "sync_state.json";
/// Legacy per-device delta file prefix (v1.8.6 and earlier). Kept for backwards-compat:
/// on upgrade we still pull any leftover `delta_*.json` so no data is lost, and compact
/// deletes them. New writes always use `OP_PREFIX`.
const LEGACY_DELTA_PREFIX: &str = "delta_";
/// Append-only op file prefix. Filenames: `op_{device_id}_{millis}.json`.
const OP_PREFIX: &str = "op_";
/// Compact when accumulated op files exceed this count…
const MAX_OPS_BEFORE_COMPACT: usize = 30;
/// …or when their total size exceeds this many bytes.
const MAX_OPS_BYTES_BEFORE_COMPACT: u64 = 2 * 1024 * 1024;

type SyncClipRow = (
    String,
    String,
    Vec<u8>,
    String,
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    bool,
    bool,
    String,
    String,
);
type SyncFolderRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
    String,
    String,
);
type SyncScratchpadRow = (
    String,
    String,
    String,
    bool,
    Option<String>,
    i64,
    String,
    String,
);

/// Full snapshot — uploaded once, then compacted periodically.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub(crate) struct SyncState {
    pub(crate) clips: Vec<SyncClip>,
    pub(crate) folders: Vec<SyncFolder>,
    #[serde(default)]
    pub(crate) scratchpads: Vec<SyncScratchpad>,
    pub(crate) tombstones: Vec<Tombstone>,
    pub(crate) device_id: String,
    pub(crate) updated_at: String,
}

/// Small delta — only contains changes since last sync.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SyncDelta {
    pub(crate) clips: Vec<SyncClip>,
    pub(crate) folders: Vec<SyncFolder>,
    #[serde(default)]
    pub(crate) scratchpads: Vec<SyncScratchpad>,
    pub(crate) tombstones: Vec<Tombstone>,
    pub(crate) device_id: String,
    pub(crate) created_at: String,
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub pushed_clips: u64,
    pub pushed_folders: u64,
    pub pulled_clips: u64,
    pub pulled_folders: u64,
    pub deleted: u64,
    pub skipped: bool,
    pub errors: Vec<String>,
    /// Uuids of everything this cycle took over from a peer (rows written, deletions
    /// applied). They are left out of the op pushed at the end of the same cycle:
    /// sending a peer's own change straight back cost an upload per pull for nothing.
    pub(crate) pulled_uuids: std::collections::HashSet<String>,
}

/// Run a sync cycle using append-only op log + periodic compaction.
///
/// Fixes a data-loss bug in v1.8.6 and earlier where every push overwrote the
/// same `delta_{device_id}.json` file, so any clips pushed between two consecutive
/// syncs by the same device would vanish if the peer had not pulled in between.
///
/// New model:
///   - Each push creates a uniquely-named `op_{device}_{millis}.json` (never overwrites).
///   - `sync_push_base_at` (RFC3339) is the "everything ≤ this has already been pushed"
///     watermark, advanced at the end of each successful sync. Decoupled from the
///     pull watermark so re-pushes after the last advance are safe.
///   - `sync_applied_ops` is the set of op file names this device has applied; every
///     other op on Drive that is not our own gets downloaded and applied. (It used to
///     be a "newest millis applied" cursor compared against the millis in the file
///     name — a timestamp from the *uploader's* clock, taken when its cycle started.
///     An op from a device whose clock ran behind, or one still uploading while a
///     later-named op was applied, sorted below the cursor and was skipped for good;
///     the next compaction then deleted it unread.)
///   - `sync_state_seen_modified` tracks the last `modifiedTime` of `sync_state.json`
///     we've reconciled against, so a remote compaction re-seeds every peer.
///   - Compaction: when op files >= MAX_OPS_BEFORE_COMPACT or their total size reaches
///     a quarter of the state (at least MAX_OPS_BYTES_BEFORE_COMPACT) — see
///     `should_compact` — rebuild full state and delete all op files (both new `op_*`
///     and legacy `delta_*`), including the op uploaded in the same cycle.
pub async fn sync_now(
    db: &Database,
    drive: &DriveClient,
    sync_images: bool,
) -> Result<SyncReport, SyncError> {
    let mut report = SyncReport::default();

    let device_id = super::get_device_id(db)
        .await
        .unwrap_or_else(|| "unknown".to_string());

    // Captured once at the start: becomes the new push_base if the cycle succeeds.
    let cycle_started_at = chrono::Utc::now();
    let cycle_started_iso = cycle_started_at.to_rfc3339();

    // Single list call fetches every file in appDataFolder. Previously we made 3–4 separate
    // list calls (find STATE_FILE, list op_*, list delta_*, list img_*) which counted against
    // Drive API quota. Now we filter locally and reuse the list for compaction + image push.
    let all_files = drive.list_files(None, None).await?;
    let state_meta = all_files.iter().find(|f| f.name == STATE_FILE).cloned();

    // 1. First-sync path — no state file on Drive yet.
    if state_meta.is_none() {
        log::info!("SYNC: First sync — uploading full state");
        let state = build_full_state(db, &device_id, sync_images).await?;
        let json = serde_json::to_vec(&state)?;

        // Image files go up before the state that references them: a peer that reads
        // the state first would find no `img_*.png` to download, store an image clip
        // with no file behind it, and never retry (the clip is then up to date).
        if sync_images {
            push_new_images(db, drive, &std::collections::HashSet::new(), &mut report).await?;
        }

        let uploaded = drive
            .upsert_file(STATE_FILE, &json, "application/json")
            .await?;
        report.pushed_clips = state.clips.len() as u64;
        report.pushed_folders = state.folders.len() as u64;

        save_setting(&db.pool, "sync_push_base_at", &cycle_started_iso).await?;
        // Nothing applied yet. Written explicitly so a leftover millis cursor from an
        // earlier connection is not used to seed the set (see `load_applied_ops`).
        save_applied_ops(db, &std::collections::HashSet::new()).await?;
        if let Some(modified) = uploaded.modified_time.as_deref() {
            save_setting(&db.pool, "sync_state_seen_modified", modified).await?;
        }
        save_setting(&db.pool, "sync_last_sync_at", &cycle_started_iso).await?;
        log::info!(
            "SYNC: First sync complete — {} clips, {} folders",
            report.pushed_clips,
            report.pushed_folders
        );
        return Ok(report);
    }
    let state_meta = state_meta.unwrap();

    // Partition once, reuse everywhere downstream.
    let op_files: Vec<super::drive::DriveFile> = all_files
        .iter()
        .filter(|f| f.name.starts_with(OP_PREFIX))
        .cloned()
        .collect();
    let legacy_files: Vec<super::drive::DriveFile> = all_files
        .iter()
        .filter(|f| f.name.starts_with(LEGACY_DELTA_PREFIX))
        .cloned()
        .collect();
    let remote_image_hashes: std::collections::HashSet<String> = all_files
        .iter()
        .filter_map(|f| {
            f.name
                .strip_prefix("img_")
                .and_then(|n| n.strip_suffix(".png"))
                .map(String::from)
        })
        .collect();

    // Load local cursors (with defaults for upgraded installs).
    let push_base_at = db
        .get_setting("sync_push_base_at")
        .await
        .map_err(|e| SyncError::Database(e.to_string()))?
        .or({
            // Migration: fall back to legacy `sync_last_sync_at` so we don't re-push everything.
            // On first sync with the new code, this just means we treat the last successful
            // legacy sync as the push watermark.
            None
        })
        .or(db.get_setting("sync_last_sync_at").await.ok().flatten())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());

    let state_seen_modified = db
        .get_setting("sync_state_seen_modified")
        .await
        .map_err(|e| SyncError::Database(e.to_string()))?;

    // 2. Reconcile against sync_state.json if a peer compacted since we last looked.
    let state_refreshed = state_meta.modified_time.as_deref() != state_seen_modified.as_deref();
    if state_refreshed {
        log::info!("SYNC: sync_state.json changed on Drive — reconciling full state");
        let data = drive.download_file(&state_meta.id).await?;
        match serde_json::from_slice::<SyncState>(&data) {
            Ok(state) => {
                let state_as_delta = SyncDelta {
                    clips: state.clips,
                    folders: state.folders,
                    scratchpads: state.scratchpads,
                    tombstones: state.tombstones,
                    device_id: state.device_id,
                    created_at: state.updated_at,
                };
                apply_delta(db, &state_as_delta, sync_images, drive, &mut report).await?;
                if let Some(modified) = state_meta.modified_time.as_deref() {
                    save_setting(&db.pool, "sync_state_seen_modified", modified).await?;
                }
            }
            Err(e) => log::warn!("SYNC: Failed to parse sync_state.json: {}", e),
        }
    }

    // 3. Pull: apply op files (new `op_*` + legacy `delta_*`) we haven't seen.
    let own_op_prefix = format!("{}{}_", OP_PREFIX, device_id);
    let own_legacy_name = format!("{}{}.json", LEGACY_DELTA_PREFIX, device_id);

    // Apply every op from another device that this one has not applied yet.
    let mut applied_ops = load_applied_ops(db, &op_files).await?;
    let pending_ops = ops_to_apply(&op_files, &own_op_prefix, &applied_ops);
    let pulled_ops = !pending_ops.is_empty();

    for op_file in pending_ops {
        let data = drive.download_file(&op_file.id).await?;
        match serde_json::from_slice::<SyncDelta>(&data) {
            Ok(delta) => {
                // Our own op under a foreign-looking name cannot normally happen;
                // either way there is nothing left to do with this file.
                if delta.device_id != device_id {
                    apply_delta(db, &delta, sync_images, drive, &mut report).await?;
                }
                applied_ops.insert(op_file.name.clone());
            }
            // Not recorded as applied, so it is tried again next cycle.
            Err(e) => log::warn!("SYNC: Failed to parse op {}: {}", op_file.name, e),
        }
    }

    // Saved right after the pull so a failure further down does not make the next
    // cycle download the same ops again. Names no longer on Drive are dropped, which
    // keeps the set as small as the op log itself.
    applied_ops.retain(|name| op_files.iter().any(|f| &f.name == name));
    save_applied_ops(db, &applied_ops).await?;

    // Apply legacy delta files once (idempotent via LWW). They'll be deleted at next compact.
    for legacy in legacy_files
        .iter()
        .filter(|f| f.name.starts_with(LEGACY_DELTA_PREFIX) && f.name != own_legacy_name)
    {
        let data = drive.download_file(&legacy.id).await?;
        match serde_json::from_slice::<SyncDelta>(&data) {
            Ok(delta) if delta.device_id != device_id => {
                log::info!("SYNC: Applying legacy delta {}", legacy.name);
                apply_delta(db, &delta, sync_images, drive, &mut report).await?;
            }
            Ok(_) => {}
            Err(e) => log::warn!("SYNC: Failed to parse legacy {}: {}", legacy.name, e),
        }
    }

    // Image clips whose file never made it to this device (see `fetch_missing_images`).
    if sync_images {
        fetch_missing_images(db, drive, &all_files).await?;
    }

    // 4. Collect local changes since push_base_at and push as a NEW op file (never overwrite).
    //    Rows this cycle just took over from a peer are that peer's changes, not
    //    ours. A local edit made after the pull carries a timestamp at or past this
    //    cycle's start, so the next cycle still picks it up.
    let pulled = std::mem::take(&mut report.pulled_uuids);
    let mut changed_clips = get_clips(db, Some(&push_base_at), sync_images).await?;
    changed_clips.retain(|clip| !pulled.contains(&clip.uuid));
    let mut changed_folders = get_folders(db, Some(&push_base_at)).await?;
    changed_folders.retain(|folder| !pulled.contains(&folder.uuid));
    let mut changed_scratchpads = get_scratchpads(db, Some(&push_base_at)).await?;
    changed_scratchpads.retain(|note| !pulled.contains(&note.uuid));
    let mut tombstones = get_tombstones(db, Some(&push_base_at)).await?;
    tombstones.retain(|tombstone| !pulled.contains(&tombstone.uuid));

    let has_local_changes = !changed_clips.is_empty()
        || !changed_folders.is_empty()
        || !changed_scratchpads.is_empty()
        || !tombstones.is_empty();

    // The op file this cycle uploads, if any — see the compaction step below.
    let mut uploaded_op: Option<super::drive::DriveFile> = None;

    if has_local_changes {
        let delta = SyncDelta {
            clips: changed_clips,
            folders: changed_folders,
            scratchpads: changed_scratchpads,
            tombstones,
            device_id: device_id.clone(),
            created_at: cycle_started_iso.clone(),
        };
        report.pushed_clips = delta.clips.len() as u64;
        report.pushed_folders = delta.folders.len() as u64;

        let op_name = format!(
            "{}{}_{}.json",
            OP_PREFIX,
            device_id,
            cycle_started_at.timestamp_millis()
        );
        let json = serde_json::to_vec(&delta)?;

        // Images before the op that references them — see the first-sync path.
        if sync_images {
            push_new_images(db, drive, &remote_image_hashes, &mut report).await?;
        }

        log::info!(
            "SYNC: Uploading op {} ({} bytes, {} clips, {} folders)",
            op_name,
            json.len(),
            delta.clips.len(),
            delta.folders.len()
        );
        uploaded_op = Some(
            drive
                .create_file(&op_name, &json, "application/json")
                .await?,
        );
    } else if !pulled_ops && !state_refreshed {
        log::info!("SYNC: No changes anywhere, skipping");
        report.skipped = true;
    }

    // 5. Compact if the op log is getting large. Counts legacy files and the op this
    //    cycle just uploaded, i.e. everything that is on Drive right now.
    let drive_size =
        |f: &super::drive::DriveFile| f.size.as_deref().and_then(|s| s.parse::<u64>().ok());
    let total_op_count = op_files
        .iter()
        .filter(|f| f.name.starts_with(OP_PREFIX))
        .count()
        + legacy_files
            .iter()
            .filter(|f| f.name.starts_with(LEGACY_DELTA_PREFIX))
            .count()
        + usize::from(uploaded_op.is_some());
    let total_op_bytes: u64 = op_files
        .iter()
        .chain(legacy_files.iter())
        .filter(|f| f.name.starts_with(OP_PREFIX) || f.name.starts_with(LEGACY_DELTA_PREFIX))
        .chain(uploaded_op.as_ref())
        .filter_map(drive_size)
        .sum();
    let state_bytes = drive_size(&state_meta).unwrap_or(0);

    if should_compact(total_op_count, total_op_bytes, state_bytes) {
        log::info!(
            "SYNC: Compacting {} op files ({} bytes) into fresh state",
            total_op_count,
            total_op_bytes
        );
        let merged_files =
            files_superseded_by_compaction(&op_files, &legacy_files, uploaded_op.as_ref());
        if let Some(new_state_meta) = compact(
            db,
            drive,
            &device_id,
            sync_images,
            &state_meta,
            &merged_files,
            &all_files,
        )
        .await?
        {
            if let Some(modified) = new_state_meta.modified_time.as_deref() {
                save_setting(&db.pool, "sync_state_seen_modified", modified).await?;
            }
        }
    }

    // 6. Advance watermarks and save.
    save_setting(&db.pool, "sync_push_base_at", &cycle_started_iso).await?;
    save_setting(&db.pool, "sync_last_sync_at", &cycle_started_iso).await?;
    super::cleanup_tombstones(db).await.ok();

    log::info!(
        "SYNC: Complete — pushed {}/{}, pulled {}/{}, deleted {}",
        report.pushed_clips,
        report.pushed_folders,
        report.pulled_clips,
        report.pulled_folders,
        report.deleted
    );

    Ok(report)
}

/// Parse the unix millis from an op filename `op_{device_id}_{millis}.json`.
/// Returns None if the format doesn't match (e.g. legacy `delta_*` files).
fn parse_op_millis(name: &str) -> Option<i64> {
    let stem = name.strip_prefix(OP_PREFIX)?.strip_suffix(".json")?;
    let millis_str = stem.rsplit_once('_')?.1;
    millis_str.parse::<i64>().ok()
}

/// Setting that holds the applied op file names as a JSON array.
const APPLIED_OPS_KEY: &str = "sync_applied_ops";

/// Op files from other devices that still have to be applied, oldest first.
///
/// The order comes from the millis in the name, i.e. the uploader's clock. It only
/// makes the apply order predictable; whether an op is applied never depends on it.
fn ops_to_apply<'a>(
    op_files: &'a [super::drive::DriveFile],
    own_op_prefix: &str,
    applied: &std::collections::HashSet<String>,
) -> Vec<&'a super::drive::DriveFile> {
    let mut pending: Vec<&super::drive::DriveFile> = op_files
        .iter()
        .filter(|f| !f.name.starts_with(own_op_prefix) && !applied.contains(&f.name))
        .collect();
    pending.sort_by(|a, b| {
        parse_op_millis(&a.name)
            .cmp(&parse_op_millis(&b.name))
            .then_with(|| a.name.cmp(&b.name))
    });
    pending
}

/// What the old "newest millis applied" cursor stood for, as a set of file names:
/// every op on Drive named at or before it. Used once, when upgrading.
fn applied_from_legacy_cursor(
    op_files: &[super::drive::DriveFile],
    cursor_ms: i64,
) -> std::collections::HashSet<String> {
    op_files
        .iter()
        .filter(|f| parse_op_millis(&f.name).is_some_and(|ms| ms <= cursor_ms))
        .map(|f| f.name.clone())
        .collect()
}

async fn load_applied_ops(
    db: &Database,
    op_files: &[super::drive::DriveFile],
) -> Result<std::collections::HashSet<String>, SyncError> {
    let stored = db
        .get_setting(APPLIED_OPS_KEY)
        .await
        .map_err(|e| SyncError::Database(e.to_string()))?;
    if let Some(raw) = stored {
        // Unreadable JSON means "nothing applied": the ops are applied once more,
        // which last-writer-wins makes harmless.
        return Ok(serde_json::from_str::<Vec<String>>(&raw)
            .unwrap_or_default()
            .into_iter()
            .collect());
    }

    // First sync after upgrading from the millis cursor (v2.1.1 and earlier).
    let cursor_ms: i64 = db
        .get_setting("sync_ops_cursor_ms")
        .await
        .map_err(|e| SyncError::Database(e.to_string()))?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Ok(applied_from_legacy_cursor(op_files, cursor_ms))
}

async fn save_applied_ops(
    db: &Database,
    applied: &std::collections::HashSet<String>,
) -> Result<(), SyncError> {
    let mut names: Vec<&String> = applied.iter().collect();
    names.sort();
    save_setting(&db.pool, APPLIED_OPS_KEY, &serde_json::to_string(&names)?).await
}

// ── Build state from DB ──

pub(crate) async fn build_full_state(
    db: &Database,
    device_id: &str,
    sync_images: bool,
) -> Result<SyncState, SyncError> {
    let clips = get_clips(db, None, sync_images).await?;
    let folders = get_folders(db, None).await?;
    let scratchpads = get_scratchpads(db, None).await?;
    let tombstones = get_tombstones(db, None).await?;

    Ok(SyncState {
        clips,
        folders,
        scratchpads,
        tombstones,
        device_id: device_id.to_string(),
        updated_at: chrono::Utc::now().to_rfc3339(),
    })
}

/// Fetch clips for sync. `since = None` returns everything (newest first, for
/// full-state snapshots); `since = Some(ts)` returns only rows changed at or after `ts`.
///
/// Row timestamps are SQLite `CURRENT_TIMESTAMP` text ("YYYY-MM-DD HH:MM:SS") but the
/// watermark is RFC3339 ("YYYY-MM-DDTHH:MM:SS…"). Compared as raw text, ' ' < 'T' hides
/// every change made on the same UTC day as the last sync, so both sides go through
/// `datetime()`. `>=` rather than `>`: rows only have second precision, so a change in
/// the same second as the watermark must still be pushed; re-sending it is harmless (LWW).
pub(crate) async fn get_clips(
    db: &Database,
    since: Option<&str>,
    sync_images: bool,
) -> Result<Vec<SyncClip>, SyncError> {
    let sql = match since {
        Some(_) => {
            "SELECT uuid, clip_type, content, text_preview, content_hash, folder_id,
                    source_app, metadata, subtype, note, paste_count, is_pinned, is_sensitive,
                    created_at, COALESCE(updated_at, created_at)
             FROM clips WHERE datetime(COALESCE(updated_at, created_at)) >= datetime(?)"
        }
        None => {
            "SELECT uuid, clip_type, content, text_preview, content_hash, folder_id,
                    source_app, metadata, subtype, note, paste_count, is_pinned, is_sensitive,
                    created_at, COALESCE(updated_at, created_at)
             FROM clips ORDER BY created_at DESC"
        }
    };
    let mut query = sqlx::query_as(sql);
    if let Some(since) = since {
        query = query.bind(since);
    }
    let rows: Vec<SyncClipRow> = query.fetch_all(&db.pool).await?;

    let mut clips = Vec::with_capacity(rows.len());
    for (
        uuid,
        clip_type,
        content,
        preview,
        hash,
        folder_id,
        source_app,
        metadata,
        subtype,
        note,
        paste_count,
        is_pinned,
        is_sensitive,
        created_at,
        updated_at,
    ) in rows
    {
        if clip_type == "image" && !sync_images {
            continue;
        }

        let folder_uuid = resolve_folder_uuid(db, folder_id).await?;
        let text_content = if clip_type != "image" {
            Some(String::from_utf8_lossy(&content).into_owned())
        } else {
            None
        };

        clips.push(SyncClip {
            uuid,
            clip_type,
            text_preview: preview,
            content_hash: hash,
            folder_uuid,
            source_app,
            metadata,
            subtype,
            note,
            paste_count,
            is_pinned,
            is_sensitive,
            created_at,
            updated_at,
            text_content,
        });
    }
    Ok(clips)
}

/// Fetch folders for sync. `since = None` returns all folders with a uuid;
/// `since = Some(ts)` returns only rows changed after `ts`.
async fn get_folders(db: &Database, since: Option<&str>) -> Result<Vec<SyncFolder>, SyncError> {
    let sql = match since {
        Some(_) => {
            "SELECT uuid, name, icon, color, position, created_at, COALESCE(updated_at, created_at)
             FROM folders WHERE uuid IS NOT NULL
               AND datetime(COALESCE(updated_at, created_at)) >= datetime(?)"
        }
        None => {
            "SELECT uuid, name, icon, color, position, created_at, COALESCE(updated_at, created_at)
             FROM folders WHERE uuid IS NOT NULL"
        }
    };
    let mut query = sqlx::query_as(sql);
    if let Some(since) = since {
        query = query.bind(since);
    }
    let rows: Vec<SyncFolderRow> = query.fetch_all(&db.pool).await?;

    Ok(rows
        .into_iter()
        .map(
            |(uuid, name, icon, color, position, created_at, updated_at)| SyncFolder {
                uuid,
                name,
                icon,
                color,
                position,
                created_at,
                updated_at,
            },
        )
        .collect())
}

/// Fetch scratchpads for sync. `since = None` returns everything (in display
/// order, for full-state snapshots); `since = Some(ts)` returns only rows
/// changed after `ts`.
async fn get_scratchpads(
    db: &Database,
    since: Option<&str>,
) -> Result<Vec<SyncScratchpad>, SyncError> {
    let sql = match since {
        Some(_) => {
            "SELECT uuid, title, content, is_pinned, color, position, created_at, COALESCE(updated_at, created_at)
         FROM scratchpads WHERE datetime(COALESCE(updated_at, created_at)) >= datetime(?)"
        }
        None => {
            "SELECT uuid, title, content, is_pinned, color, position, created_at, COALESCE(updated_at, created_at)
         FROM scratchpads ORDER BY position ASC"
        }
    };
    let mut query = sqlx::query_as(sql);
    if let Some(since) = since {
        query = query.bind(since);
    }
    let rows: Vec<SyncScratchpadRow> = query.fetch_all(&db.pool).await?;

    Ok(rows
        .into_iter()
        .map(
            |(uuid, title, content, is_pinned, color, position, created_at, updated_at)| {
                SyncScratchpad {
                    uuid,
                    title,
                    content,
                    is_pinned,
                    color,
                    position,
                    created_at,
                    updated_at,
                }
            },
        )
        .collect())
}

/// Fetch tombstones for sync. `since = None` returns every retained tombstone
/// (full-state snapshots); `since = Some(ts)` returns only deletions recorded
/// at or after `ts`, so a delta does not re-upload the whole 30-day backlog on
/// every cycle.
pub(crate) async fn get_tombstones(
    db: &Database,
    since: Option<&str>,
) -> Result<Vec<Tombstone>, SyncError> {
    let rows: Vec<(String, String, String)> = match since {
        Some(since) => {
            sqlx::query_as(
                "SELECT uuid, entity_type, deleted_at FROM sync_tombstones
                 WHERE datetime(deleted_at) >= datetime(?)",
            )
            .bind(since)
            .fetch_all(&db.pool)
            .await?
        }
        None => {
            sqlx::query_as("SELECT uuid, entity_type, deleted_at FROM sync_tombstones")
                .fetch_all(&db.pool)
                .await?
        }
    };

    Ok(rows
        .into_iter()
        .map(|(uuid, et, da)| Tombstone {
            uuid,
            entity_type: et,
            deleted_at: da,
        })
        .collect())
}

async fn resolve_folder_uuid(
    db: &Database,
    folder_id: Option<i64>,
) -> Result<Option<String>, SyncError> {
    if let Some(fid) = folder_id {
        Ok(sqlx::query_scalar("SELECT uuid FROM folders WHERE id = ?")
            .bind(fid)
            .fetch_optional(&db.pool)
            .await?
            .flatten())
    } else {
        Ok(None)
    }
}

// ── Apply delta to local DB ──

pub(crate) async fn apply_delta(
    db: &Database,
    delta: &SyncDelta,
    sync_images: bool,
    drive: &DriveClient,
    report: &mut SyncReport,
) -> Result<(), SyncError> {
    // Deletions made on this device that the peer did not know about when it wrote
    // this delta. Delete wins (same rule `apply_tombstones` uses for remote
    // deletions), so those rows must not be re-created from the peer's copy.
    let deleted_locally = local_tombstone_uuids(db).await?;

    // Folders first: a clip resolves its `folder_uuid` against the local folders
    // table, so a folder arriving in the same delta has to exist before its clips
    // are applied. (Clips used to go first — on a new device, or whenever a folder
    // and its clips arrived together, every such clip landed outside its folder and
    // stayed there, because its timestamp then matched the remote one.)
    apply_folder_changes(db, delta, &deleted_locally, report).await?;
    merge_synced_artifact_folders(db, report).await?;
    apply_clip_changes(db, delta, sync_images, drive, &deleted_locally, report).await?;
    apply_scratchpad_changes(db, delta, &deleted_locally, report).await?;
    apply_tombstones(db, delta, report).await?;
    Ok(())
}

/// Uuids of everything deleted on this device and still inside the tombstone
/// retention window (clips, folders and scratchpads share one uuid namespace).
async fn local_tombstone_uuids(
    db: &Database,
) -> Result<std::collections::HashSet<String>, SyncError> {
    Ok(
        sqlx::query_scalar::<_, String>("SELECT uuid FROM sync_tombstones")
            .fetch_all(&db.pool)
            .await?
            .into_iter()
            .collect(),
    )
}

/// This device's own history limits (Settings → maximum items, auto-delete after N
/// days, image auto-delete), reduced to one question: would a clip arriving from a
/// peer be trimmed again straight away?
///
/// The limits are per device and their trims are not synced, so a peer with a
/// longer history keeps offering the trimmed clips back. Without this check every
/// snapshot from that peer re-inserted all of them — tens of thousands of rows on a
/// device limited to a few hundred — only for the next trim to delete them again.
#[derive(Debug, Default)]
struct LocalRetention {
    /// Unprotected clips created before this (unix seconds) are auto-deleted.
    older_than: Option<i64>,
    /// Same, for image clips only.
    image_older_than: Option<i64>,
    /// With the history at its maximum size: creation time of the oldest
    /// unprotected clip that still fits. Anything older is over the limit.
    oldest_kept: Option<i64>,
}

impl LocalRetention {
    async fn load(db: &Database) -> Self {
        async fn positive(db: &Database, key: &str) -> Option<i64> {
            db.get_setting(key)
                .await
                .ok()
                .flatten()
                .and_then(|value| value.parse::<i64>().ok())
                .filter(|value| *value > 0)
        }
        const DAY: i64 = 24 * 60 * 60;
        let now = chrono::Utc::now().timestamp();

        let older_than = positive(db, "auto_delete_days")
            .await
            .map(|d| now - d * DAY);

        let image_auto_delete = db
            .get_setting("image_auto_delete")
            .await
            .ok()
            .flatten()
            .is_some_and(|value| value == "true");
        let image_older_than = match positive(db, "image_delete_days").await {
            Some(days) if image_auto_delete => Some(now - days * DAY),
            _ => None,
        };

        let oldest_kept = match positive(db, "max_items").await {
            Some(max_items) => sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(unixepoch(created_at), 0) FROM clips
                 WHERE folder_id IS NULL AND is_pinned = 0
                 ORDER BY created_at DESC LIMIT 1 OFFSET ?",
            )
            .bind(max_items - 1)
            .fetch_optional(&db.pool)
            .await
            .ok()
            .flatten(),
            None => None,
        };

        Self {
            older_than,
            image_older_than,
            oldest_kept,
        }
    }

    /// `folder_id` is the local folder the clip would land in. Pinned and filed
    /// clips are exempt from every limit, exactly as in the trims themselves.
    fn would_trim(&self, clip: &SyncClip, folder_id: Option<i64>) -> bool {
        if folder_id.is_some() || clip.is_pinned {
            return false;
        }
        let created = crate::clipboard::sync_timestamp(&clip.created_at);
        if created == 0 {
            return false; // unreadable timestamp: keep the clip
        }
        self.older_than.is_some_and(|cutoff| created < cutoff)
            || (clip.clip_type == "image"
                && self.image_older_than.is_some_and(|cutoff| created < cutoff))
            || self.oldest_kept.is_some_and(|oldest| created < oldest)
    }
}

/// Image clips are stored on disk as `{content_hash}.png`, so a hash coming from
/// Drive ends up in a file path. Real hashes are hex digests; anything carrying a
/// separator, a dot or other punctuation could point outside the images folder.
fn is_plain_hash(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Pull remote clip changes into the local DB (last-writer-wins by updated_at).
async fn apply_clip_changes(
    db: &Database,
    delta: &SyncDelta,
    sync_images: bool,
    drive: &DriveClient,
    deleted_locally: &std::collections::HashSet<String>,
    report: &mut SyncReport,
) -> Result<(), SyncError> {
    let retention = LocalRetention::load(db).await;

    // Build local lookup for conflict resolution
    let local_clips: std::collections::HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>(
            "SELECT uuid, COALESCE(updated_at, created_at) FROM clips",
        )
        .fetch_all(&db.pool)
        .await?
        .into_iter()
        .collect();

    for clip in &delta.clips {
        if clip.clip_type == "image" && !sync_images {
            continue;
        }
        if deleted_locally.contains(&clip.uuid) {
            continue;
        }
        if clip.clip_type == "image" && !is_plain_hash(&clip.content_hash) {
            log::warn!(
                "SYNC: Skipping image clip {} with malformed content hash",
                clip.uuid
            );
            continue;
        }

        let should_apply = match local_clips.get(&clip.uuid) {
            None => true,
            Some(local_ts) => clip.updated_at > *local_ts,
        };
        if !should_apply {
            continue;
        }

        let folder_id: Option<i64> = if let Some(ref fuuid) = clip.folder_uuid {
            sqlx::query_scalar("SELECT id FROM folders WHERE uuid = ?")
                .bind(fuuid)
                .fetch_optional(&db.pool)
                .await?
        } else {
            None
        };

        let content = resolve_clip_content(db, drive, clip, sync_images).await?;

        if local_clips.contains_key(&clip.uuid) {
            // UUID match — update in place
            sqlx::query(
                "UPDATE clips SET clip_type=?, content=?, text_preview=?, content_hash=?,
                        folder_id=?, source_app=?, metadata=?, subtype=?, note=?,
                        paste_count=MAX(paste_count,?), is_pinned=?, is_sensitive=?, updated_at=?
                 WHERE uuid=?",
            )
            .bind(&clip.clip_type)
            .bind(&content)
            .bind(&clip.text_preview)
            .bind(&clip.content_hash)
            .bind(folder_id)
            .bind(&clip.source_app)
            .bind(&clip.metadata)
            .bind(&clip.subtype)
            .bind(&clip.note)
            .bind(clip.paste_count)
            .bind(clip.is_pinned)
            .bind(clip.is_sensitive)
            .bind(&clip.updated_at)
            .bind(&clip.uuid)
            .execute(&db.pool)
            .await?;
        } else {
            // UUID not found locally — check if same content already exists (e.g. after DB repair)
            let existing_by_hash: Option<String> =
                sqlx::query_scalar("SELECT uuid FROM clips WHERE content_hash = ? LIMIT 1")
                    .bind(&clip.content_hash)
                    .fetch_optional(&db.pool)
                    .await?;

            if let Some(local_uuid) = existing_by_hash {
                // Same content exists with different UUID — adopt remote UUID and update
                sqlx::query(
                    "UPDATE clips SET uuid=?, clip_type=?, text_preview=?, folder_id=?,
                            source_app=?, metadata=?, subtype=?, note=?,
                            paste_count=MAX(paste_count,?), is_pinned=?, is_sensitive=?, updated_at=?
                     WHERE uuid=?"
                )
                .bind(&clip.uuid).bind(&clip.clip_type).bind(&clip.text_preview)
                .bind(folder_id).bind(&clip.source_app).bind(&clip.metadata)
                .bind(&clip.subtype).bind(&clip.note).bind(clip.paste_count)
                .bind(clip.is_pinned).bind(clip.is_sensitive)
                .bind(&clip.updated_at).bind(&local_uuid)
                .execute(&db.pool).await?;
            } else {
                // Truly new clip. Leave it out if this device's own history
                // limits would delete it again right away.
                if retention.would_trim(clip, folder_id) {
                    continue;
                }
                // Insert
                sqlx::query(
                    "INSERT INTO clips (uuid, clip_type, content, text_preview, content_hash,
                            folder_id, is_deleted, source_app, metadata, subtype, note,
                            paste_count, is_pinned, is_sensitive, created_at, last_accessed, updated_at)
                     VALUES (?,?,?,?,?,?,0,?,?,?,?,?,?,?,?,?,?)"
                )
                .bind(&clip.uuid).bind(&clip.clip_type).bind(&content)
                .bind(&clip.text_preview).bind(&clip.content_hash)
                .bind(folder_id).bind(&clip.source_app).bind(&clip.metadata)
                .bind(&clip.subtype).bind(&clip.note).bind(clip.paste_count)
                .bind(clip.is_pinned).bind(clip.is_sensitive)
                .bind(&clip.created_at).bind(&clip.updated_at).bind(&clip.updated_at)
                .execute(&db.pool).await?;
            }
        }
        crate::clipboard::add_to_search_cache_with_metadata(
            &clip.uuid,
            &clip.text_preview,
            folder_id,
            clip.note.as_deref(),
            clip.is_pinned,
            crate::clipboard::sync_timestamp(&clip.created_at),
        );
        report.pulled_clips += 1;
        report.pulled_uuids.insert(clip.uuid.clone());
    }
    Ok(())
}

/// Resolve the local `content` blob for an incoming clip. For images the blob
/// is the image filename; the image file itself is fetched from Drive (with a
/// regenerated thumbnail) when it is not already on disk.
async fn resolve_clip_content(
    db: &Database,
    drive: &DriveClient,
    clip: &SyncClip,
    sync_images: bool,
) -> Result<Vec<u8>, SyncError> {
    if clip.clip_type != "image" {
        return Ok(clip
            .text_content
            .as_deref()
            .unwrap_or("")
            .as_bytes()
            .to_vec());
    }

    let img_filename = format!("{}.png", clip.content_hash);
    if sync_images {
        let image_path = db.images_dir.join(&img_filename);
        if !image_path.exists() {
            let drive_img_name = format!("img_{}.png", clip.content_hash);
            if let Some(img_file) = drive.find_file_by_name(&drive_img_name).await? {
                match drive.download_file(&img_file.id).await {
                    Ok(img_bytes) => store_image_file(db, &clip.content_hash, &img_bytes),
                    // Not fatal: `fetch_missing_images` retries on the next cycle.
                    Err(e) => log::warn!("SYNC: Failed to download {}: {}", drive_img_name, e),
                }
            }
        }
    }
    Ok(img_filename.into_bytes())
}

/// Write a downloaded image and its thumbnail into the images folder.
fn store_image_file(db: &Database, content_hash: &str, bytes: &[u8]) {
    let image_path = db.images_dir.join(format!("{content_hash}.png"));
    if let Err(e) = std::fs::write(&image_path, bytes) {
        log::warn!("SYNC: Failed to save image {}: {}", content_hash, e);
        return;
    }
    if let Some(thumb) = crate::clipboard::generate_thumbnail(bytes) {
        let thumb_path = db.images_dir.join(format!("{content_hash}_thumb.jpg"));
        let _ = std::fs::write(&thumb_path, &thumb);
    }
}

/// Download image files that local image clips reference but that are not on disk.
///
/// An image clip can arrive before its file: the peer was still uploading it, the
/// download failed, or a compaction pruned the file between two uploads. The clip
/// row is then already up to date, so `apply_clip_changes` never looks at it again —
/// without this pass the clip would stay a broken thumbnail for good.
async fn fetch_missing_images(
    db: &Database,
    drive: &DriveClient,
    all_files: &[super::drive::DriveFile],
) -> Result<(), SyncError> {
    let remote: std::collections::HashMap<&str, &str> = all_files
        .iter()
        .filter_map(|f| {
            f.name
                .strip_prefix("img_")
                .and_then(|n| n.strip_suffix(".png"))
                .map(|hash| (hash, f.id.as_str()))
        })
        .collect();
    if remote.is_empty() {
        return Ok(());
    }

    let on_disk: std::collections::HashSet<String> = std::fs::read_dir(&db.images_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();

    let hashes: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT content_hash FROM clips WHERE clip_type = 'image'")
            .fetch_all(&db.pool)
            .await?;

    for hash in hashes {
        if !is_plain_hash(&hash) || on_disk.contains(&format!("{hash}.png")) {
            continue;
        }
        let Some(file_id) = remote.get(hash.as_str()) else {
            continue;
        };
        match drive.download_file(file_id).await {
            Ok(bytes) => {
                log::info!("SYNC: Recovered missing image {}", hash);
                store_image_file(db, &hash, &bytes);
            }
            Err(e) => log::warn!("SYNC: Failed to recover image {}: {}", hash, e),
        }
    }
    Ok(())
}

/// Pull remote folder changes (keeps local names on UUID match).
async fn apply_folder_changes(
    db: &Database,
    delta: &SyncDelta,
    deleted_locally: &std::collections::HashSet<String>,
    report: &mut SyncReport,
) -> Result<(), SyncError> {
    let local_folders: std::collections::HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>(
            "SELECT uuid, COALESCE(updated_at, created_at) FROM folders WHERE uuid IS NOT NULL",
        )
        .fetch_all(&db.pool)
        .await?
        .into_iter()
        .collect();

    for folder in &delta.folders {
        // Skip folders with "(synced)" suffix — these are artifacts from a previous bug
        if folder.name.ends_with(" (synced)") {
            log::info!(
                "Sync: skipping artifact folder '{}' (uuid={})",
                folder.name,
                folder.uuid
            );
            continue;
        }
        if deleted_locally.contains(&folder.uuid) {
            continue;
        }

        let should_apply = match local_folders.get(&folder.uuid) {
            None => true,
            Some(local_ts) => folder.updated_at > *local_ts,
        };
        if !should_apply {
            continue;
        }

        if local_folders.contains_key(&folder.uuid) {
            // UUID match — update in place, name included: a rename is a change like
            // any other. (The name used to be left alone, so a folder renamed on one
            // device kept its old name on every other one.) Folder names are unique,
            // so if a *different* local folder already has that name, this one keeps
            // its current name rather than failing the whole sync.
            let name_taken: Option<i64> =
                sqlx::query_scalar("SELECT id FROM folders WHERE name = ? AND uuid IS NOT ?")
                    .bind(&folder.name)
                    .bind(&folder.uuid)
                    .fetch_optional(&db.pool)
                    .await?;
            if name_taken.is_some() {
                log::info!(
                    "Sync: folder {} not renamed to '{}', another folder has that name",
                    folder.uuid,
                    folder.name
                );
            }
            sqlx::query(
                "UPDATE folders SET name=CASE WHEN ? THEN name ELSE ? END,
                        icon=?, color=?, position=?, updated_at=? WHERE uuid=?",
            )
            .bind(name_taken.is_some())
            .bind(&folder.name)
            .bind(&folder.icon)
            .bind(&folder.color)
            .bind(folder.position)
            .bind(&folder.updated_at)
            .bind(&folder.uuid)
            .execute(&db.pool)
            .await?;
        } else {
            // UUID not found locally — check if same-name folder exists (e.g. after DB repair)
            let existing_by_name: Option<i64> =
                sqlx::query_scalar("SELECT id FROM folders WHERE name = ?")
                    .bind(&folder.name)
                    .fetch_optional(&db.pool)
                    .await?;

            if let Some(local_id) = existing_by_name {
                // Same-name folder exists — adopt remote UUID (reconcile identity)
                log::info!(
                    "Sync: reconciling folder '{}' — adopting remote uuid={}",
                    folder.name,
                    folder.uuid
                );
                sqlx::query("UPDATE folders SET uuid=?, icon=?, color=?, position=?, updated_at=? WHERE id=?")
                    .bind(&folder.uuid).bind(&folder.icon).bind(&folder.color)
                    .bind(folder.position).bind(&folder.updated_at).bind(local_id)
                    .execute(&db.pool).await?;
            } else {
                // Truly new folder — insert
                sqlx::query("INSERT INTO folders (uuid, name, icon, color, position, created_at, updated_at) VALUES (?,?,?,?,?,?,?)")
                    .bind(&folder.uuid).bind(&folder.name).bind(&folder.icon).bind(&folder.color)
                    .bind(folder.position).bind(&folder.created_at).bind(&folder.updated_at)
                    .execute(&db.pool).await?;
            }
        }
        report.pulled_folders += 1;
        report.pulled_uuids.insert(folder.uuid.clone());
    }
    Ok(())
}

/// Merge legacy "(synced)" artifact folders (from an old sync bug) back into
/// their originals, moving their clips over.
async fn merge_synced_artifact_folders(
    db: &Database,
    report: &mut SyncReport,
) -> Result<(), SyncError> {
    let synced_folders: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM folders WHERE name LIKE '% (synced)'")
            .fetch_all(&db.pool)
            .await
            .unwrap_or_default();
    for (synced_id, synced_name) in &synced_folders {
        let orig_name = synced_name.trim_end_matches(" (synced)");
        let orig_id: Option<i64> = sqlx::query_scalar("SELECT id FROM folders WHERE name = ?")
            .bind(orig_name)
            .fetch_optional(&db.pool)
            .await
            .unwrap_or(None);
        if let Some(oid) = orig_id {
            let _ = sqlx::query("UPDATE clips SET folder_id = ? WHERE folder_id = ?")
                .bind(oid)
                .bind(synced_id)
                .execute(&db.pool)
                .await;
            let _ = sqlx::query("DELETE FROM folders WHERE id = ?")
                .bind(synced_id)
                .execute(&db.pool)
                .await;
            log::info!(
                "Sync cleanup: merged '{}' into '{}'",
                synced_name,
                orig_name
            );
        } else {
            let _ = sqlx::query("UPDATE folders SET name = ? WHERE id = ?")
                .bind(orig_name)
                .bind(synced_id)
                .execute(&db.pool)
                .await;
            log::info!("Sync cleanup: renamed '{}' → '{}'", synced_name, orig_name);
        }
        report.deleted += 1;
    }
    Ok(())
}

/// Pull remote scratchpad changes (last-writer-wins by updated_at).
async fn apply_scratchpad_changes(
    db: &Database,
    delta: &SyncDelta,
    deleted_locally: &std::collections::HashSet<String>,
    report: &mut SyncReport,
) -> Result<(), SyncError> {
    let local_scratchpads: std::collections::HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>(
            "SELECT uuid, COALESCE(updated_at, created_at) FROM scratchpads",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();

    for sp in &delta.scratchpads {
        if deleted_locally.contains(&sp.uuid) {
            continue;
        }
        let should_apply = match local_scratchpads.get(&sp.uuid) {
            None => true,
            Some(local_ts) => sp.updated_at > *local_ts,
        };
        if !should_apply {
            continue;
        }

        if local_scratchpads.contains_key(&sp.uuid) {
            sqlx::query("UPDATE scratchpads SET title=?, content=?, is_pinned=?, color=?, position=?, updated_at=? WHERE uuid=?")
                .bind(&sp.title).bind(&sp.content).bind(sp.is_pinned).bind(&sp.color)
                .bind(sp.position).bind(&sp.updated_at).bind(&sp.uuid)
                .execute(&db.pool).await?;
        } else {
            sqlx::query("INSERT INTO scratchpads (uuid, title, content, is_pinned, color, position, created_at, updated_at) VALUES (?,?,?,?,?,?,?,?)")
                .bind(&sp.uuid).bind(&sp.title).bind(&sp.content).bind(sp.is_pinned).bind(&sp.color)
                .bind(sp.position).bind(&sp.created_at).bind(&sp.updated_at)
                .execute(&db.pool).await?;
        }
        report.pulled_uuids.insert(sp.uuid.clone());
    }
    Ok(())
}

/// Apply remote deletions (tombstones) for clips, folders, and scratchpads.
async fn apply_tombstones(
    db: &Database,
    delta: &SyncDelta,
    report: &mut SyncReport,
) -> Result<(), SyncError> {
    for tombstone in &delta.tombstones {
        let entity_type = tombstone.entity_type.as_str();
        let is_bulk = entity_type == crate::sync::BULK_CLIP_TOMBSTONE;
        if !is_bulk && !matches!(entity_type, "clip" | "folder" | "scratchpad") {
            continue;
        }

        // A bulk action (Clear all, cleanups) leaves pinned and filed clips alone on
        // the device that runs it. The same goes here: a clip that was pinned or
        // put in a folder on *this* device since the last sync is not swept away.
        if is_bulk {
            let protected: Option<bool> = sqlx::query_scalar(
                "SELECT folder_id IS NOT NULL OR is_pinned = 1 FROM clips WHERE uuid=?",
            )
            .bind(&tombstone.uuid)
            .fetch_optional(&db.pool)
            .await?;
            if protected == Some(true) {
                continue;
            }
        }

        // Keep the deletion on record here too. A full-state snapshot only carries
        // the tombstones its author has in this table, so a device that compacted
        // after applying a peer's deletion used to write a snapshot without it —
        // and a third device that had not synced yet kept the row for good.
        sqlx::query(
            "INSERT OR IGNORE INTO sync_tombstones (uuid, entity_type, deleted_at) VALUES (?, ?, ?)",
        )
        .bind(&tombstone.uuid)
        .bind(entity_type)
        .bind(&tombstone.deleted_at)
        .execute(&db.pool)
        .await?;
        report.pulled_uuids.insert(tombstone.uuid.clone());

        match entity_type {
            "clip" | crate::sync::BULK_CLIP_TOMBSTONE => {
                if let Some((clip_type, content)) = sqlx::query_as::<_, (String, Vec<u8>)>(
                    "SELECT clip_type, content FROM clips WHERE uuid=?",
                )
                .bind(&tombstone.uuid)
                .fetch_optional(&db.pool)
                .await?
                {
                    if clip_type == "image" {
                        db.remove_image_and_thumb(&String::from_utf8_lossy(&content));
                    }
                    sqlx::query("DELETE FROM clips WHERE uuid=?")
                        .bind(&tombstone.uuid)
                        .execute(&db.pool)
                        .await?;
                    crate::clipboard::remove_from_search_cache(&tombstone.uuid);
                    report.deleted += 1;
                }
            }
            "folder" => {
                if let Some(fid) =
                    sqlx::query_scalar::<_, i64>("SELECT id FROM folders WHERE uuid=?")
                        .bind(&tombstone.uuid)
                        .fetch_optional(&db.pool)
                        .await?
                {
                    // Collect affected clip uuids BEFORE the update so we can patch the cache
                    let affected: Vec<String> =
                        sqlx::query_scalar("SELECT uuid FROM clips WHERE folder_id=?")
                            .bind(fid)
                            .fetch_all(&db.pool)
                            .await
                            .unwrap_or_default();
                    sqlx::query("UPDATE clips SET folder_id=NULL, updated_at=CURRENT_TIMESTAMP WHERE folder_id=?")
                        .bind(fid).execute(&db.pool).await?;
                    sqlx::query("DELETE FROM folders WHERE id=?")
                        .bind(fid)
                        .execute(&db.pool)
                        .await?;
                    // Patch in-memory search cache so clips are no longer associated with the deleted folder
                    {
                        let mut cache = crate::clipboard::SEARCH_CACHE.write();
                        for uuid in &affected {
                            if let Some(entry) = cache.get_mut(uuid) {
                                entry.folder_id = None;
                            }
                        }
                    }
                    report.deleted += 1;
                }
            }
            "scratchpad" => {
                let deleted = sqlx::query("DELETE FROM scratchpads WHERE uuid=?")
                    .bind(&tombstone.uuid)
                    .execute(&db.pool)
                    .await?;
                if deleted.rows_affected() > 0 {
                    report.deleted += 1;
                }
            }
            _ => {}
        }
    }

    Ok(())
}

// ── Compact: merge all deltas into full state ──

/// Whether the op log on Drive is worth folding into a fresh state snapshot.
///
/// Compacting re-uploads the whole history and makes every other device download it
/// again, so the byte threshold scales with the state: a fixed 2 MB made a device with
/// a 100+ MB history re-upload all of it after any moderately large push. Ops are
/// folded once they reach a quarter of the state (never less than
/// `MAX_OPS_BYTES_BEFORE_COMPACT`), or once there are too many files to fetch.
fn should_compact(op_count: usize, op_bytes: u64, state_bytes: u64) -> bool {
    op_count >= MAX_OPS_BEFORE_COMPACT
        || op_bytes >= MAX_OPS_BYTES_BEFORE_COMPACT.max(state_bytes / 4)
}

/// Every op file a fresh state snapshot makes redundant: the ops that were on Drive
/// when the cycle started, plus the op this cycle uploaded itself.
///
/// That last one matters. The snapshot is built after the upload, so it already
/// contains those changes; if the op stayed on Drive, a large one (≥
/// `MAX_OPS_BYTES_BEFORE_COMPACT`) would trip the threshold again on the very next
/// sync and force a second upload of the entire history for no new data.
fn files_superseded_by_compaction(
    op_files: &[super::drive::DriveFile],
    legacy_files: &[super::drive::DriveFile],
    uploaded_op: Option<&super::drive::DriveFile>,
) -> Vec<super::drive::DriveFile> {
    op_files
        .iter()
        .chain(legacy_files)
        .chain(uploaded_op)
        .cloned()
        .collect()
}

/// How long an unreferenced `img_*.png` is left alone before compaction prunes it.
/// A peer uploads its image files *before* the op that references them, so for a
/// moment a brand-new image looks exactly like an orphan.
const ORPHAN_IMAGE_GRACE_HOURS: i64 = 24;

fn is_past_orphan_grace(
    file: &super::drive::DriveFile,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    file.modified_time
        .as_deref()
        .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
        .is_some_and(|modified| {
            now.signed_duration_since(modified) > chrono::Duration::hours(ORPHAN_IMAGE_GRACE_HOURS)
        })
}

/// Image clips as Drive currently knows them: those in the state snapshot plus
/// those in the op files about to be folded, newest version of each.
///
/// Needed by a device that has "sync images" switched off. It never stores other
/// devices' image clips, so a snapshot built from its own database would silently
/// drop every one of them from the shared history.
async fn remote_image_clips(
    drive: &DriveClient,
    state_meta: &super::drive::DriveFile,
    op_files: &[super::drive::DriveFile],
) -> Result<Vec<SyncClip>, SyncError> {
    let mut newest: std::collections::HashMap<String, SyncClip> = std::collections::HashMap::new();
    let mut absorb = |clips: Vec<SyncClip>| {
        for clip in clips.into_iter().filter(|c| c.clip_type == "image") {
            let is_newer = newest
                .get(&clip.uuid)
                .is_none_or(|known| clip.updated_at > known.updated_at);
            if is_newer {
                newest.insert(clip.uuid.clone(), clip);
            }
        }
    };

    let state: SyncState = serde_json::from_slice(&drive.download_file(&state_meta.id).await?)?;
    absorb(state.clips);
    for file in op_files {
        let data = drive.download_file(&file.id).await?;
        match serde_json::from_slice::<SyncDelta>(&data) {
            Ok(delta) => absorb(delta.clips),
            Err(e) => log::warn!(
                "SYNC: Failed to parse {} while compacting: {}",
                file.name,
                e
            ),
        }
    }
    Ok(newest.into_values().collect())
}

async fn compact(
    db: &Database,
    drive: &DriveClient,
    device_id: &str,
    sync_images: bool,
    state_meta: &super::drive::DriveFile,
    op_files: &[super::drive::DriveFile],
    all_files: &[super::drive::DriveFile],
) -> Result<Option<super::drive::DriveFile>, SyncError> {
    // Another device may have compacted since this cycle listed the files. Its
    // snapshot contains changes this device has not seen (it deleted the ops that
    // carried them), so overwriting it now would erase them for everyone. Leave it;
    // the next cycle reconciles against that snapshot first.
    let current = drive.find_file_by_name(STATE_FILE).await?;
    let unchanged = current
        .as_ref()
        .is_some_and(|f| f.id == state_meta.id && f.modified_time == state_meta.modified_time);
    if !unchanged {
        log::info!("SYNC: sync_state.json changed during this cycle, skipping compaction");
        return Ok(None);
    }

    let mut state = build_full_state(db, device_id, sync_images).await?;
    if !sync_images {
        let deleted = local_tombstone_uuids(db).await?;
        let carried = remote_image_clips(drive, state_meta, op_files).await?;
        state
            .clips
            .extend(carried.into_iter().filter(|c| !deleted.contains(&c.uuid)));
    }

    // Upload fresh full state
    let json = serde_json::to_vec(&state)?;
    let new_state_meta = drive
        .update_file(&state_meta.id, &json, "application/json")
        .await?;

    // Delete all op log files (both new-style and legacy)
    let mut removed = 0usize;
    for file in op_files {
        if (file.name.starts_with(OP_PREFIX) || file.name.starts_with(LEGACY_DELTA_PREFIX))
            && drive.delete_file(&file.id).await.is_ok()
        {
            removed += 1;
        }
    }

    // Prune orphan Drive images: anything matching img_{hash}.png that no clip references.
    // Reuses the file list fetched at the start of sync_now — no extra Drive call.
    let mut orphan_images = 0usize;
    if sync_images {
        let now = chrono::Utc::now();
        let referenced: std::collections::HashSet<String> = state
            .clips
            .iter()
            .filter(|c| c.clip_type == "image")
            .map(|c| c.content_hash.clone())
            .collect();
        for img in all_files {
            let is_orphan = img
                .name
                .strip_prefix("img_")
                .and_then(|n| n.strip_suffix(".png"))
                .map(|hash| !referenced.contains(hash))
                .unwrap_or(false);
            if is_orphan
                && is_past_orphan_grace(img, now)
                && drive.delete_file(&img.id).await.is_ok()
            {
                orphan_images += 1;
            }
        }
    }

    log::info!("SYNC: Compacted — {} clips, {} folders in state, {} op files removed, {} orphan images removed",
        state.clips.len(), state.folders.len(), removed, orphan_images);
    Ok(Some(new_state_meta))
}

// ── Image sync ──

async fn push_new_images(
    db: &Database,
    drive: &DriveClient,
    remote_hashes: &std::collections::HashSet<String>,
    report: &mut SyncReport,
) -> Result<(), SyncError> {
    use futures::stream::{self, StreamExt};

    let local_images: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT content_hash, content FROM clips WHERE clip_type = 'image'")
            .fetch_all(&db.pool)
            .await?;

    // Build upload work set — read bytes upfront so the concurrent tasks don't fight over the disk.
    let to_upload: Vec<(String, Vec<u8>)> = local_images
        .into_iter()
        .filter(|(hash, _)| !remote_hashes.contains(hash))
        .filter_map(|(hash, content)| {
            let filename = String::from_utf8_lossy(&content).into_owned();
            let path = db.images_dir.join(&filename);
            if !path.exists() {
                return None;
            }
            match std::fs::read(&path) {
                Ok(bytes) if bytes.len() <= 10_000_000 => Some((hash, bytes)),
                Ok(bytes) => {
                    log::info!(
                        "SYNC: Skipping large image {} ({}MB)",
                        hash,
                        bytes.len() / 1_000_000
                    );
                    None
                }
                Err(e) => {
                    log::warn!("SYNC: Failed to read image {}: {}", filename, e);
                    None
                }
            }
        })
        .collect();

    if to_upload.is_empty() {
        return Ok(());
    }

    // Upload up to 4 images concurrently — bounded so we don't DOS Drive's rate limits.
    const IMAGE_UPLOAD_CONCURRENCY: usize = 4;
    let results: Vec<Result<(), String>> = stream::iter(to_upload)
        .map(|(hash, bytes)| async move {
            let drive_name = format!("img_{}.png", hash);
            drive
                .upsert_file(&drive_name, &bytes, "image/png")
                .await
                .map(|_| ())
                .map_err(|e| format!("push image {}: {}", hash, e))
        })
        .buffer_unordered(IMAGE_UPLOAD_CONCURRENCY)
        .collect()
        .await;

    for r in results {
        if let Err(msg) = r {
            log::warn!("SYNC: {}", msg);
            report.errors.push(msg);
        }
    }
    Ok(())
}

// ── Helpers ──

async fn save_setting(pool: &sqlx::SqlitePool, key: &str, value: &str) -> Result<(), SyncError> {
    sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
        .bind(key)
        .bind(value)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod apply_tests {
    use super::{apply_delta, SyncDelta, SyncReport};
    use crate::database::Database;
    use crate::sync::drive::DriveClient;
    use crate::sync::models::{SyncClip, SyncFolder, Tombstone};

    async fn setup_test_db() -> Database {
        let temp_dir =
            std::env::temp_dir().join(format!("clippaste_sync_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("test.db");
        let db = Database::new(db_path.to_str().unwrap(), &temp_dir).await;
        db.migrate().await.expect("Migration should succeed");
        db
    }

    fn text_clip(uuid: &str, folder_uuid: Option<&str>) -> SyncClip {
        SyncClip {
            uuid: uuid.to_string(),
            clip_type: "text".to_string(),
            text_preview: format!("text of {uuid}"),
            content_hash: format!("hash-{uuid}"),
            folder_uuid: folder_uuid.map(String::from),
            source_app: None,
            metadata: None,
            subtype: None,
            note: None,
            paste_count: 0,
            is_pinned: false,
            is_sensitive: false,
            created_at: "2026-01-01 10:00:00".to_string(),
            updated_at: "2026-01-01 10:00:00".to_string(),
            text_content: Some(format!("text of {uuid}")),
        }
    }

    fn delta(clips: Vec<SyncClip>, folders: Vec<SyncFolder>) -> SyncDelta {
        SyncDelta {
            clips,
            folders,
            scratchpads: Vec::new(),
            tombstones: Vec::<Tombstone>::new(),
            device_id: "peer".to_string(),
            created_at: "2026-01-01T10:00:00Z".to_string(),
        }
    }

    /// A folder and the clips inside it usually arrive together (new device, or a
    /// folder created and filled between two syncs). The clips must end up in it.
    #[tokio::test]
    async fn clip_lands_in_a_folder_that_arrives_in_the_same_delta() {
        let _cache_lock = crate::clipboard::SEARCH_CACHE_TEST_LOCK.lock().await;
        let db = setup_test_db().await;
        let drive = DriveClient::new("unused");
        let mut report = SyncReport::default();

        let incoming = delta(
            vec![text_clip("sync-order-clip", Some("sync-order-folder"))],
            vec![SyncFolder {
                uuid: "sync-order-folder".to_string(),
                name: "Work".to_string(),
                icon: None,
                color: None,
                position: 0,
                created_at: "2026-01-01 09:00:00".to_string(),
                updated_at: "2026-01-01 09:00:00".to_string(),
            }],
        );
        apply_delta(&db, &incoming, false, &drive, &mut report)
            .await
            .unwrap();

        let folder_id: i64 =
            sqlx::query_scalar("SELECT id FROM folders WHERE uuid = 'sync-order-folder'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        let clip_folder: Option<i64> =
            sqlx::query_scalar("SELECT folder_id FROM clips WHERE uuid = 'sync-order-clip'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        crate::clipboard::remove_from_search_cache("sync-order-clip");

        assert_eq!(clip_folder, Some(folder_id));
    }

    /// Deleted here, still present in a peer's snapshot (it had not seen the
    /// deletion yet): the clip must stay deleted, not come back from the snapshot.
    #[tokio::test]
    async fn locally_deleted_clip_is_not_resurrected_by_a_peer_snapshot() {
        let _cache_lock = crate::clipboard::SEARCH_CACHE_TEST_LOCK.lock().await;
        let db = setup_test_db().await;
        let drive = DriveClient::new("unused");
        let mut report = SyncReport::default();

        crate::sync::record_tombstone(&db, "sync-deleted-clip", "clip")
            .await
            .unwrap();

        let incoming = delta(
            vec![
                text_clip("sync-deleted-clip", None),
                text_clip("sync-kept-clip", None),
            ],
            Vec::new(),
        );
        apply_delta(&db, &incoming, false, &drive, &mut report)
            .await
            .unwrap();

        let uuids: Vec<String> = sqlx::query_scalar("SELECT uuid FROM clips ORDER BY uuid")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        crate::clipboard::remove_from_search_cache("sync-kept-clip");

        assert_eq!(uuids, ["sync-kept-clip"]);
        assert_eq!(report.pulled_clips, 1);
    }

    /// A deletion received from a peer is kept on record locally (so a snapshot
    /// written by this device still carries it) and is not pushed straight back.
    #[tokio::test]
    async fn remote_deletion_is_recorded_and_not_echoed() {
        let _cache_lock = crate::clipboard::SEARCH_CACHE_TEST_LOCK.lock().await;
        let db = setup_test_db().await;
        let drive = DriveClient::new("unused");
        let mut report = SyncReport::default();

        let mut incoming = delta(vec![text_clip("sync-echo-clip", None)], Vec::new());
        incoming.tombstones.push(Tombstone {
            uuid: "sync-remote-deleted".to_string(),
            entity_type: "clip".to_string(),
            deleted_at: "2026-01-01 11:00:00".to_string(),
        });
        apply_delta(&db, &incoming, false, &drive, &mut report)
            .await
            .unwrap();
        crate::clipboard::remove_from_search_cache("sync-echo-clip");

        let recorded: Option<String> = sqlx::query_scalar(
            "SELECT deleted_at FROM sync_tombstones WHERE uuid = 'sync-remote-deleted'",
        )
        .fetch_optional(&db.pool)
        .await
        .unwrap();
        assert_eq!(recorded.as_deref(), Some("2026-01-01 11:00:00"));

        assert!(report.pulled_uuids.contains("sync-echo-clip"));
        assert!(report.pulled_uuids.contains("sync-remote-deleted"));
    }

    async fn insert_local_clip(db: &Database, uuid: &str, folder_id: Option<i64>, pinned: bool) {
        sqlx::query(
            "INSERT INTO clips (uuid, clip_type, content, text_preview, content_hash, folder_id, is_deleted, is_pinned, created_at, last_accessed)
             VALUES (?, 'text', 'x', 'x', ?, ?, 0, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        )
        .bind(uuid)
        .bind(format!("hash-{uuid}"))
        .bind(folder_id)
        .bind(pinned)
        .execute(&db.pool)
        .await
        .unwrap();
    }

    /// "Clear all" on another device removes the plain clips here too, but not one
    /// that was pinned or filed on this device in the meantime.
    #[tokio::test]
    async fn bulk_deletion_from_a_peer_spares_pinned_and_filed_clips() {
        let _cache_lock = crate::clipboard::SEARCH_CACHE_TEST_LOCK.lock().await;
        let db = setup_test_db().await;
        let drive = DriveClient::new("unused");
        let mut report = SyncReport::default();

        sqlx::query("INSERT INTO folders (uuid, name) VALUES ('bulk-folder', 'Keep')")
            .execute(&db.pool)
            .await
            .unwrap();
        let folder_id: i64 =
            sqlx::query_scalar("SELECT id FROM folders WHERE uuid = 'bulk-folder'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        insert_local_clip(&db, "bulk-plain", None, false).await;
        insert_local_clip(&db, "bulk-pinned", None, true).await;
        insert_local_clip(&db, "bulk-filed", Some(folder_id), false).await;

        let mut incoming = delta(Vec::new(), Vec::new());
        for uuid in ["bulk-plain", "bulk-pinned", "bulk-filed"] {
            incoming.tombstones.push(Tombstone {
                uuid: uuid.to_string(),
                entity_type: crate::sync::BULK_CLIP_TOMBSTONE.to_string(),
                deleted_at: "2026-01-01 11:00:00".to_string(),
            });
        }
        apply_delta(&db, &incoming, false, &drive, &mut report)
            .await
            .unwrap();

        let left: Vec<String> = sqlx::query_scalar("SELECT uuid FROM clips ORDER BY uuid")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(left, ["bulk-filed", "bulk-pinned"]);

        // Only the deletion that was carried out is on record: a tombstone for a
        // clip that is still here would block every later update to it.
        let recorded: Vec<String> = sqlx::query_scalar("SELECT uuid FROM sync_tombstones")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(recorded, ["bulk-plain"]);
    }

    /// The local half of "Clear all": one tombstone per clip the DELETE will remove.
    #[tokio::test]
    async fn bulk_tombstones_cover_exactly_the_matching_clips() {
        let db = setup_test_db().await;
        insert_local_clip(&db, "clear-plain", None, false).await;
        insert_local_clip(&db, "clear-pinned", None, true).await;

        crate::sync::tombstone_clips_where(&db.pool, "folder_id IS NULL AND is_pinned = 0", None)
            .await
            .unwrap();

        let recorded: Vec<(String, String)> =
            sqlx::query_as("SELECT uuid, entity_type FROM sync_tombstones")
                .fetch_all(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            recorded,
            [("clear-plain".to_string(), "clip_bulk".to_string())]
        );
    }

    /// A device limited to a short history must not take back, from a peer with a
    /// longer one, the clips its own limits would delete again at once.
    #[test]
    fn clips_the_local_limits_would_trim_are_not_taken_from_a_peer() {
        let mut old = text_clip("retention-old", None);
        old.created_at = "2026-01-01 10:00:00".to_string();
        let old_ts = crate::clipboard::sync_timestamp(&old.created_at);

        let no_limits = super::LocalRetention::default();
        assert!(!no_limits.would_trim(&old, None));

        let by_age = super::LocalRetention {
            older_than: Some(old_ts + 60),
            ..Default::default()
        };
        assert!(by_age.would_trim(&old, None));
        // Filed or pinned clips are exempt, as in the trims themselves.
        assert!(!by_age.would_trim(&old, Some(1)));
        let mut pinned = old.clone();
        pinned.is_pinned = true;
        assert!(!by_age.would_trim(&pinned, None));

        // History full: older than the oldest clip that still fits → over the limit.
        let full = super::LocalRetention {
            oldest_kept: Some(old_ts + 60),
            ..Default::default()
        };
        assert!(full.would_trim(&old, None));
        let room = super::LocalRetention {
            oldest_kept: Some(old_ts - 60),
            ..Default::default()
        };
        assert!(!room.would_trim(&old, None));

        // The image limit applies to image clips only.
        let images_only = super::LocalRetention {
            image_older_than: Some(old_ts + 60),
            ..Default::default()
        };
        assert!(!images_only.would_trim(&old, None));
    }

    fn folder(uuid: &str, name: &str, updated_at: &str) -> SyncFolder {
        SyncFolder {
            uuid: uuid.to_string(),
            name: name.to_string(),
            icon: None,
            color: None,
            position: 0,
            created_at: "2026-01-01 09:00:00".to_string(),
            updated_at: updated_at.to_string(),
        }
    }

    async fn folder_name(db: &Database, uuid: &str) -> String {
        sqlx::query_scalar("SELECT name FROM folders WHERE uuid = ?")
            .bind(uuid)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    /// Renaming a folder on one device renames it on the others.
    #[tokio::test]
    async fn folder_rename_from_a_peer_is_applied() {
        let db = setup_test_db().await;
        let drive = DriveClient::new("unused");
        let mut report = SyncReport::default();
        sqlx::query(
            "INSERT INTO folders (uuid, name, updated_at) VALUES ('rename-a', 'Work', '2026-01-01 09:00:00')",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let incoming = delta(
            Vec::new(),
            vec![folder("rename-a", "Projects", "2026-01-02 09:00:00")],
        );
        apply_delta(&db, &incoming, false, &drive, &mut report)
            .await
            .unwrap();

        assert_eq!(folder_name(&db, "rename-a").await, "Projects");
    }

    /// Folder names are unique. A rename that would collide with another local
    /// folder is skipped — the rest of the sync must still go through.
    #[tokio::test]
    async fn folder_rename_onto_an_existing_name_keeps_the_local_name() {
        let db = setup_test_db().await;
        let drive = DriveClient::new("unused");
        let mut report = SyncReport::default();
        sqlx::query(
            "INSERT INTO folders (uuid, name, updated_at) VALUES
             ('rename-b', 'Work', '2026-01-01 09:00:00'),
             ('rename-c', 'Projects', '2026-01-01 09:00:00')",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let incoming = delta(
            Vec::new(),
            vec![folder("rename-b", "Projects", "2026-01-02 09:00:00")],
        );
        apply_delta(&db, &incoming, false, &drive, &mut report)
            .await
            .unwrap();

        assert_eq!(folder_name(&db, "rename-b").await, "Work");
        assert_eq!(folder_name(&db, "rename-c").await, "Projects");
    }

    #[test]
    fn image_hash_from_a_peer_cannot_leave_the_images_folder() {
        assert!(super::is_plain_hash(&"a".repeat(64)));
        assert!(!super::is_plain_hash("../../evil"));
        assert!(!super::is_plain_hash("sub\\file"));
        assert!(!super::is_plain_hash(""));
    }
}

#[cfg(test)]
mod op_log_tests {
    use super::{applied_from_legacy_cursor, is_past_orphan_grace, ops_to_apply};
    use crate::sync::drive::DriveFile;
    use std::collections::HashSet;

    fn file(name: &str) -> DriveFile {
        DriveFile {
            id: format!("id-{name}"),
            name: name.to_string(),
            modified_time: None,
            mime_type: None,
            size: None,
        }
    }

    fn names(files: Vec<&DriveFile>) -> Vec<&str> {
        files.into_iter().map(|f| f.name.as_str()).collect()
    }

    /// The case the millis cursor lost: an op named *earlier* than one already
    /// applied (its device's clock runs behind, or it was still uploading when the
    /// later-named op was pulled). It has not been applied, so it must be.
    #[test]
    fn op_named_earlier_than_an_applied_one_is_still_applied() {
        let ops = [file("op_b_2000.json"), file("op_c_1500.json")];
        let applied: HashSet<String> = ["op_b_2000.json".to_string()].into();

        assert_eq!(
            names(ops_to_apply(&ops, "op_self_", &applied)),
            ["op_c_1500.json"]
        );
    }

    #[test]
    fn own_and_applied_ops_are_left_out_and_the_rest_is_oldest_first() {
        let ops = [
            file("op_b_300.json"),
            file("op_self_250.json"),
            file("op_c_100.json"),
            file("op_b_200.json"),
        ];
        let applied: HashSet<String> = ["op_b_200.json".to_string()].into();

        assert_eq!(
            names(ops_to_apply(&ops, "op_self_", &applied)),
            ["op_c_100.json", "op_b_300.json"]
        );
    }

    /// Upgrading keeps the old cursor's meaning: nothing at or before it is replayed.
    #[test]
    fn legacy_cursor_becomes_the_set_of_ops_named_at_or_before_it() {
        let ops = [
            file("op_b_100.json"),
            file("op_b_200.json"),
            file("op_c_201.json"),
        ];

        let mut seeded: Vec<String> = applied_from_legacy_cursor(&ops, 200).into_iter().collect();
        seeded.sort();
        assert_eq!(seeded, ["op_b_100.json", "op_b_200.json"]);
        assert!(applied_from_legacy_cursor(&ops, 0).is_empty());
    }

    /// A peer uploads image files before the op that references them, so a fresh
    /// unreferenced image is not an orphan yet.
    #[test]
    fn only_old_unreferenced_images_are_pruned() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-14T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let with_time = |ts: Option<&str>| DriveFile {
            modified_time: ts.map(String::from),
            ..file("img_abc.png")
        };

        assert!(!is_past_orphan_grace(
            &with_time(Some("2026-12-14T11:59:00Z")),
            now
        ));
        assert!(is_past_orphan_grace(
            &with_time(Some("2026-12-12T11:00:00Z")),
            now
        ));
        // No usable timestamp: keep the file rather than guess.
        assert!(!is_past_orphan_grace(&with_time(None), now));
    }
}

#[cfg(test)]
mod compaction_tests {
    use super::{files_superseded_by_compaction, should_compact};
    use crate::sync::drive::DriveFile;

    fn file(name: &str) -> DriveFile {
        DriveFile {
            id: format!("id-{name}"),
            name: name.to_string(),
            modified_time: None,
            mime_type: None,
            size: None,
        }
    }

    /// A sync that uploads an op and then compacts must remove that op as well.
    /// Otherwise it is still on Drive next time, and a large one triggers another
    /// full-state upload although nothing changed.
    #[test]
    fn compaction_removes_the_op_uploaded_in_the_same_cycle() {
        let ops = [file("op_other_1.json"), file("op_other_2.json")];
        let legacy = [file("delta_old.json")];
        let uploaded = file("op_self_3.json");

        let names: Vec<String> = files_superseded_by_compaction(&ops, &legacy, Some(&uploaded))
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(
            names,
            [
                "op_other_1.json",
                "op_other_2.json",
                "delta_old.json",
                "op_self_3.json"
            ]
        );

        // Nothing uploaded this cycle: only what was already on Drive.
        assert_eq!(files_superseded_by_compaction(&ops, &legacy, None).len(), 3);
    }

    const MB: u64 = 1024 * 1024;

    #[test]
    fn small_state_compacts_at_the_fixed_floor() {
        assert!(!should_compact(3, MB, 4 * MB));
        assert!(should_compact(3, 2 * MB, 4 * MB));
    }

    /// With a 120 MB history, a 17 MB push used to force a full re-upload (2 MB limit).
    #[test]
    fn large_state_tolerates_ops_up_to_a_quarter_of_its_size() {
        assert!(!should_compact(2, 17 * MB, 120 * MB));
        assert!(!should_compact(5, 29 * MB, 120 * MB));
        assert!(should_compact(5, 30 * MB, 120 * MB));
    }

    #[test]
    fn many_op_files_compact_regardless_of_size() {
        assert!(!should_compact(29, 1024, 120 * MB));
        assert!(should_compact(30, 1024, 120 * MB));
    }

    /// Drive did not report the state size: fall back to the fixed floor.
    #[test]
    fn unknown_state_size_uses_the_fixed_floor() {
        assert!(should_compact(1, 2 * MB, 0));
        assert!(!should_compact(1, 2 * MB - 1, 0));
    }
}
