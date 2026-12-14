use crate::database::Database;
use crate::sync;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

/// Account the sync cursors below were built against (survives a disconnect).
const CURSOR_ACCOUNT_KEY: &str = "sync_cursor_account";
/// Per-account sync progress; see `sync::protocol::sync_now`.
const SYNC_CURSOR_KEYS: &[&str] = &[
    "sync_push_base_at",
    "sync_ops_cursor_ms",
    "sync_applied_ops",
    "sync_state_seen_modified",
    "sync_last_sync_at",
];

#[tauri::command]
pub async fn get_sync_status(
    db: tauri::State<'_, Arc<Database>>,
) -> Result<sync::models::SyncStatus, String> {
    Ok(sync::get_sync_status(&db).await)
}

#[tauri::command]
pub async fn get_sync_settings(
    db: tauri::State<'_, Arc<Database>>,
) -> Result<sync::models::SyncSettings, String> {
    Ok(sync::get_sync_settings(&db).await)
}

#[tauri::command]
pub async fn save_sync_settings(
    settings: sync::models::SyncSettings,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<(), String> {
    sync::save_sync_settings(&db, &settings)
        .await
        .map_err(|e| e.to_string())
}

/// Start the Google OAuth2 authorization flow.
#[tauri::command]
pub async fn gdrive_authorize(
    db: tauri::State<'_, Arc<Database>>,
    app: AppHandle,
) -> Result<String, String> {
    log::info!("SYNC: Starting Google Drive authorization...");
    let (tokens, email) = sync::oauth::authorize().await.map_err(|e| {
        log::error!("SYNC: Authorization failed: {}", e);
        e.to_string()
    })?;
    log::info!("SYNC: Authorization successful for {}", email);

    let pool = &db.pool;

    // The sync cursors (push watermark, op cursor, last seen state) describe what
    // this device has exchanged with one particular account's Drive. Carried over
    // to a different account they made everything older than the last sync look
    // "already uploaded", so the new account never received it.
    let previous_account = match db.get_setting(CURSOR_ACCOUNT_KEY).await {
        Ok(Some(account)) => Some(account),
        _ => db.get_setting("sync_email").await.ok().flatten(),
    };
    if previous_account.is_some_and(|account| !account.eq_ignore_ascii_case(&email)) {
        log::info!("SYNC: Connected a different account, resetting sync cursors");
        for key in SYNC_CURSOR_KEYS {
            sqlx::query("DELETE FROM settings WHERE key = ?")
                .bind(key)
                .execute(pool)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    save_setting(pool, CURSOR_ACCOUNT_KEY, &email).await?;

    // Save tokens to DB
    save_setting(pool, "sync_access_token", &tokens.access_token).await?;
    save_setting(pool, "sync_refresh_token", &tokens.refresh_token).await?;
    save_setting(
        pool,
        "sync_token_expires_at",
        &tokens.expires_at.to_string(),
    )
    .await?;
    save_setting(pool, "sync_email", &email).await?;

    let _ = app.emit("sync-status-changed", ());

    Ok(email)
}

/// Disconnect Google Drive.
#[tauri::command]
pub async fn gdrive_disconnect(
    db: tauri::State<'_, Arc<Database>>,
    app: AppHandle,
) -> Result<(), String> {
    let pool = &db.pool;

    // Revoke token
    if let Ok(Some(token)) = db.get_setting("sync_access_token").await {
        sync::oauth::revoke_token(&token).await.ok();
    }

    // Remember which account the sync cursors belong to; `gdrive_authorize` resets
    // them if a different account is connected next.
    if let Ok(Some(email)) = db.get_setting("sync_email").await {
        save_setting(pool, CURSOR_ACCOUNT_KEY, &email).await?;
    }

    // Clear all sync settings. With `sync_enabled` gone the background task idles
    // on its own.
    for key in &[
        "sync_access_token",
        "sync_refresh_token",
        "sync_token_expires_at",
        "sync_email",
        "sync_enabled",
        "sync_last_sync_at",
        "sync_last_report",
        "sync_last_error",
    ] {
        let _ = sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(key)
            .execute(pool)
            .await;
    }

    let _ = app.emit("sync-status-changed", ());

    Ok(())
}

/// Trigger a manual sync.
#[tauri::command]
pub async fn sync_now(
    db: tauri::State<'_, Arc<Database>>,
    app: AppHandle,
) -> Result<String, String> {
    let _ = app.emit("sync-status-changed", ());
    let result = sync::execute_sync(&db).await;
    let _ = app.emit("sync-status-changed", ());
    result
}

async fn save_setting(pool: &sqlx::SqlitePool, key: &str, value: &str) -> Result<(), String> {
    sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
        .bind(key)
        .bind(value)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
