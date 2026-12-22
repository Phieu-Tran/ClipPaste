use crate::database::Database;
use dark_light::Mode;
use std::str::FromStr;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

async fn save_setting_value(
    pool: &sqlx::SqlitePool,
    key: &str,
    value: impl ToString,
) -> Result<(), String> {
    sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
        .bind(key)
        .bind(value.to_string())
        .execute(pool)
        .await
        .map_err(|e| format!("Failed to save setting {}: {}", key, e))?;
    Ok(())
}

#[derive(serde::Serialize)]
pub struct WindowEffectSupport {
    platform: &'static str,
    best_effect: &'static str,
    effects: Vec<WindowEffectSupportItem>,
}

#[derive(serde::Serialize)]
pub struct WindowEffectSupportItem {
    id: &'static str,
    supported: bool,
}

#[tauri::command]
pub fn get_window_effect_support() -> WindowEffectSupport {
    #[cfg(target_os = "windows")]
    {
        use window_vibrancy::{best_supported_effect, is_effect_supported, Effect};

        fn effect_id(effect: Effect) -> &'static str {
            match effect {
                Effect::Clear => "clear",
                Effect::Blur => "blur",
                Effect::Acrylic => "acrylic",
                Effect::Mica => "mica",
                Effect::Tabbed => "mica_alt",
            }
        }

        WindowEffectSupport {
            platform: "windows",
            best_effect: effect_id(best_supported_effect()),
            effects: vec![
                WindowEffectSupportItem {
                    id: "mica_alt",
                    supported: is_effect_supported(Effect::Tabbed),
                },
                WindowEffectSupportItem {
                    id: "mica",
                    supported: is_effect_supported(Effect::Mica),
                },
                WindowEffectSupportItem {
                    id: "acrylic",
                    supported: is_effect_supported(Effect::Acrylic),
                },
                WindowEffectSupportItem {
                    id: "blur",
                    supported: is_effect_supported(Effect::Blur),
                },
                WindowEffectSupportItem {
                    id: "clear",
                    supported: true,
                },
            ],
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        WindowEffectSupport {
            platform: "other",
            best_effect: "clear",
            effects: vec![
                WindowEffectSupportItem {
                    id: "mica_alt",
                    supported: false,
                },
                WindowEffectSupportItem {
                    id: "mica",
                    supported: false,
                },
                WindowEffectSupportItem {
                    id: "acrylic",
                    supported: false,
                },
                WindowEffectSupportItem {
                    id: "blur",
                    supported: false,
                },
                WindowEffectSupportItem {
                    id: "clear",
                    supported: true,
                },
            ],
        }
    }
}

#[tauri::command]
pub async fn get_settings(
    app: AppHandle,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<serde_json::Value, String> {
    use tauri_plugin_autostart::ManagerExt;
    let pool = &db.pool;

    let mut settings = serde_json::json!({
        "max_items": 0,
        "auto_delete_days": 0,
        "startup_with_windows": false, // Default, will override below
        "show_in_taskbar": false,
        "hotkey": "Ctrl+Shift+V",
        "theme": "dark",
        "interface_theme": "default",
        "language": "en",
        "font_family": "system",
        "ui_density": "comfortable",
        "mica_effect": "clear",
        "auto_paste": true,
        "sensitive_detection": true,
        "tamper_detection": true,
        "ignore_ghost_clips": false,
        "image_auto_delete": false,
        "image_delete_days": 14
    });

    if let Ok(rows) = sqlx::query_as::<_, (String, String)>(r#"SELECT key, value FROM settings"#)
        .fetch_all(pool)
        .await
    {
        for (key, value) in rows {
            match key.as_str() {
                "mica_effect" | "theme" | "hotkey" | "interface_theme" | "font_family"
                | "language" | "ui_density" => {
                    settings[&key] = serde_json::json!(value);
                }
                "ignore_ghost_clips"
                | "auto_paste"
                | "sensitive_detection"
                | "tamper_detection"
                | "image_auto_delete" => {
                    if let Ok(b) = value.parse::<bool>() {
                        settings[&key] = serde_json::json!(b);
                    }
                }
                "max_items" | "auto_delete_days" | "image_delete_days" => {
                    if let Ok(num) = value.parse::<i64>() {
                        settings[&key] = serde_json::json!(num);
                    }
                }
                _ => {}
            }
        }
    }

    // Check actual autostart status
    if let Ok(is_enabled) = app.autolaunch().is_enabled() {
        settings["startup_with_windows"] = serde_json::json!(is_enabled);
        log::info!("autostart enabled: {}", is_enabled);
    } else {
        log::info!("autostart not enabled");
    }

    Ok(settings)
}

/// Integer settings: (key, min, max). A value <= 0 is stored as 0 (disabled/unlimited),
/// anything else is clamped into [min, max].
const INT_SETTINGS: &[(&str, i64, i64)] = &[
    ("max_items", 10, 100_000),
    ("auto_delete_days", 1, 3650),
    ("image_delete_days", 1, 3650),
];

/// Boolean settings saved verbatim.
const BOOL_SETTINGS: &[&str] = &[
    "image_auto_delete",
    "auto_paste",
    "sensitive_detection",
    "tamper_detection",
    "ignore_ghost_clips",
];

/// Enum-style string settings: (key, allowed values).
const STRING_SETTINGS: &[(&str, &[&str])] = &[
    ("theme", &["light", "dark", "system"]),
    (
        "interface_theme",
        &[
            "default",
            "glass",
            "graphite",
            "ember",
            "mint",
            "mono",
            "aurora",
            "cobalt",
            "rose",
            "solar",
            "forest",
            "circuit",
            "cyber",
            "synthwave",
            "candy",
            "ocean",
            "sunset",
            "royal",
            "ice",
            "bloom",
        ],
    ),
    ("font_family", &["system", "rounded", "mono", "readable"]),
    ("ui_density", &["comfortable", "compact"]),
    ("language", &["en", "vi"]),
    (
        "mica_effect",
        &[
            "best",
            "best_glow",
            "clear",
            "clear_focus",
            "clear_neon",
            "mica",
            "mica_soft",
            "mica_alt",
            "mica_alt_luxe",
            "acrylic",
            "acrylic_frost",
            "acrylic_tint",
            "blur",
            "blur_vivid",
        ],
    ),
];

#[tauri::command]
pub async fn save_settings(
    app: AppHandle,
    settings: serde_json::Value,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let pool = &db.pool;

    for &(key, min, max) in INT_SETTINGS {
        if let Some(value) = settings.get(key).and_then(|v| v.as_i64()) {
            let value = if value <= 0 { 0 } else { value.clamp(min, max) };
            save_setting_value(pool, key, value).await?;
        }
    }

    for &key in BOOL_SETTINGS {
        if let Some(value) = settings.get(key).and_then(|v| v.as_bool()) {
            save_setting_value(pool, key, value).await?;
        }
    }

    for &(key, allowed) in STRING_SETTINGS {
        if let Some(value) = settings.get(key).and_then(|v| v.as_str()) {
            if !allowed.contains(&value) {
                return Err(format!("Invalid {}: {}", key, value));
            }
            save_setting_value(pool, key, value).await?;
        }
    }

    // Always re-apply window effect when theme or mica_effect might have changed
    let theme_str = settings
        .get("theme")
        .and_then(|v| v.as_str())
        .unwrap_or("system");
    let mica_effect = settings
        .get("mica_effect")
        .and_then(|v| v.as_str())
        .unwrap_or("clear");
    if let Some(win) = app.get_webview_window("main") {
        // get current system theme
        let current_theme = if theme_str == "light" {
            tauri::Theme::Light
        } else if theme_str == "dark" {
            tauri::Theme::Dark
        } else {
            let mode = dark_light::detect().map_err(|e| {
                log::error!(
                    "THEME: Failed to detect system theme: {:?} via dark_light::detect()",
                    e
                );
                e.to_string()
            })?;

            let theme2 = match mode {
                Mode::Dark => tauri::Theme::Dark,
                Mode::Light => tauri::Theme::Light,
                _ => tauri::Theme::Light,
            };

            log::info!(
                "THEME: win.theme(): {:?}, dark_light::detectd(): {:?}",
                win.theme(),
                theme2
            );

            // sometimes win.theme() is not right. don't why for now..
            // win.theme().unwrap_or_else(|err| {
            //     log::error!("THEME: Failed to get system theme: {:?}, defaulting to Light", err);
            //     tauri::Theme::Light
            // })
            theme2
        };
        log::info!(
            "THEME:Applying window effect: {} with theme: {:?} (setting:{:?}",
            mica_effect,
            current_theme,
            theme_str
        );
        crate::apply_window_effect(&win, mica_effect, &current_theme);
    }

    if let Some(hotkey) = settings.get("hotkey").and_then(|v| v.as_str()) {
        // Validate hotkey format and strength before saving.
        validate_global_hotkey(hotkey, "main hotkey")?;
        let scratchpad_hotkey = db
            .get_setting("scratchpad_hotkey")
            .await
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| "Ctrl+Shift+S".to_string());
        if hotkey.eq_ignore_ascii_case(&scratchpad_hotkey) {
            return Err("Main hotkey conflicts with scratchpad hotkey".to_string());
        }
        save_setting_value(pool, "hotkey", hotkey).await?;
    }

    if let Some(startup) = settings
        .get("startup_with_windows")
        .and_then(|v| v.as_bool())
    {
        let current_state = app
            .autolaunch()
            .is_enabled()
            .map_err(|e| format!("Failed to read autostart state: {}", e))?;
        if startup != current_state {
            if startup {
                app.autolaunch()
                    .enable()
                    .map_err(|e| format!("Failed to enable autostart: {}", e))?;
            } else if let Err(e) = app.autolaunch().disable() {
                return Err(format!("Failed to disable autostart: {}", e));
            }
        }
    }

    // Reload settings cache after changes
    crate::clipboard::load_settings_cache(&db.pool).await;

    Ok(())
}

#[tauri::command]
pub async fn cleanup_old_image_clips(
    days: i64,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<u64, String> {
    let days = days.clamp(1, 3650);
    // A cleanup the user runs by hand is a deletion like any other, so it syncs.
    // (The automatic retention limits use the same DB function without this: they
    // are this device's own setting and stay local.) Same condition as the DELETE
    // in `delete_old_image_clips`.
    crate::sync::tombstone_clips_where(
        &db.pool,
        "clip_type = 'image' AND folder_id IS NULL AND is_pinned = 0
         AND created_at < datetime('now', '-' || ? || ' days')",
        Some(days),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(db.delete_old_image_clips(days).await)
}

#[tauri::command]
pub async fn preview_old_image_cleanup(
    days: i64,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<crate::database::ImageCleanupPreview, String> {
    let days = days.clamp(1, 3650);
    Ok(db.preview_old_image_cleanup(days).await)
}

#[tauri::command]
pub async fn cleanup_old_clips(
    days: i64,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<u64, String> {
    let days = days.clamp(1, 3650);
    // Synced, like `cleanup_old_image_clips`. Same condition as `delete_old_clips`.
    crate::sync::tombstone_clips_where(
        &db.pool,
        "clip_type != 'image' AND folder_id IS NULL AND is_pinned = 0
         AND created_at < datetime('now', '-' || ? || ' days')",
        Some(days),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(db.delete_old_clips(days).await)
}

#[tauri::command]
pub async fn preview_old_clip_cleanup(
    days: i64,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<crate::database::ClipCleanupPreview, String> {
    let days = days.clamp(1, 3650);
    Ok(db.preview_old_clip_cleanup(days).await)
}

#[tauri::command]
pub async fn get_clipboard_history_size(
    db: tauri::State<'_, Arc<Database>>,
) -> Result<i64, String> {
    let pool = &db.pool;

    let count: i64 = sqlx::query_scalar::<_, i64>(r#"SELECT COUNT(*) FROM clips"#)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(count)
}

#[tauri::command]
pub async fn clear_clipboard_history(db: tauri::State<'_, Arc<Database>>) -> Result<(), String> {
    let pool = &db.pool;

    // Only delete soft-deleted clips that are NOT in any folder
    // No-op: soft delete no longer used, all deletes are hard deletes now
    // Kept for API compatibility
    sqlx::query(r#"SELECT 1"#)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn clear_all_clips(
    app: AppHandle,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<(), String> {
    use tauri::Emitter;
    let pool = &db.pool;

    // Clean up image files before deleting (skip pinned)
    let image_clips: Vec<(Vec<u8>,)> = sqlx::query_as(
        "SELECT content FROM clips WHERE folder_id IS NULL AND is_pinned = 0 AND clip_type = 'image'"
    ).fetch_all(pool).await.map_err(|e| e.to_string())?;
    for (content,) in &image_clips {
        db.remove_image_and_thumb(&String::from_utf8_lossy(content));
    }

    // Protect pinned clips from bulk clear. The tombstones make the clear reach the
    // other synced devices; without them those devices kept everything, and handed
    // it all back to this one the next time one of them wrote a snapshot.
    const UNPROTECTED: &str = "folder_id IS NULL AND is_pinned = 0";
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    crate::sync::tombstone_clips_where(&mut *tx, UNPROTECTED, None)
        .await
        .map_err(|e| e.to_string())?;
    sqlx::query("DELETE FROM clips WHERE folder_id IS NULL AND is_pinned = 0")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;

    // Rebuild in-memory search cache (deleted clips must be removed)
    crate::clipboard::load_search_cache(pool).await;
    // Optimize query planner after bulk delete
    let _ = sqlx::query("PRAGMA optimize").execute(pool).await;

    // Notify main window to refresh
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.emit("clipboard-change", ());
    }
    Ok(())
}

#[tauri::command]
pub async fn remove_duplicate_clips(db: tauri::State<'_, Arc<Database>>) -> Result<i64, String> {
    let pool = &db.pool;

    // Only remove duplicates from unprotected clips (not in folder, not pinned).
    // Tombstoned first so the removal syncs — see `clear_all_clips`.
    const DUPLICATES: &str = "folder_id IS NULL AND is_pinned = 0
        AND id NOT IN (
            SELECT MIN(id)
            FROM clips
            WHERE folder_id IS NULL AND is_pinned = 0
            GROUP BY content_hash
        )";
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    crate::sync::tombstone_clips_where(&mut *tx, DUPLICATES, None)
        .await
        .map_err(|e| e.to_string())?;
    let result = sqlx::query(
        r#"
        DELETE FROM clips
        WHERE folder_id IS NULL AND is_pinned = 0
        AND id NOT IN (
            SELECT MIN(id)
            FROM clips
            WHERE folder_id IS NULL AND is_pinned = 0
            GROUP BY content_hash
        )
    "#,
    )
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;

    // Rebuild in-memory search cache (deleted duplicates must be removed)
    if result.rows_affected() > 0 {
        crate::clipboard::load_search_cache(pool).await;
        let _ = sqlx::query("PRAGMA optimize").execute(pool).await;
    }

    Ok(result.rows_affected() as i64)
}

fn is_shortcut_modifier(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "ctrl"
            | "control"
            | "shift"
            | "alt"
            | "option"
            | "super"
            | "meta"
            | "cmd"
            | "command"
            | "win"
    )
}

fn validate_global_hotkey(hotkey: &str, label: &str) -> Result<Shortcut, String> {
    let shortcut = Shortcut::from_str(hotkey).map_err(|e| format!("Invalid {}: {:?}", label, e))?;
    let tokens: Vec<&str> = hotkey
        .split('+')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect();
    let modifier_count = tokens
        .iter()
        .filter(|token| is_shortcut_modifier(token))
        .count();
    let key_count = tokens.len().saturating_sub(modifier_count);

    if modifier_count < 2 || key_count != 1 {
        return Err(format!(
            "{} must use at least two modifiers plus one key, for example Ctrl+Shift+V or Ctrl+Alt+V",
            label
        ));
    }

    Ok(shortcut)
}

fn get_or_create_scratchpad_window(app: &AppHandle) -> Result<(WebviewWindow, bool), String> {
    if let Some(window) = app.get_webview_window("scratchpad") {
        return Ok((window, false));
    }

    let window = WebviewWindowBuilder::new(
        app,
        "scratchpad",
        WebviewUrl::App("index.html?window=scratchpad&open=1".into()),
    )
    .title("Scratchpad")
    .inner_size(16.0, 100.0)
    .resizable(false)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .visible(false)
    .focused(false)
    .build()
    .map_err(|e| format!("Failed to create scratchpad window: {:?}", e))?;

    Ok((window, true))
}

fn position_scratchpad_for_list(window: &WebviewWindow) {
    const EXPANDED_WIDTH: f64 = 320.0;
    const EXPANDED_HEIGHT_RATIO: f64 = 0.75;

    if let Some(monitor) = crate::get_monitor_at_cursor(window) {
        let scale = monitor.scale_factor();
        let size = monitor.size();
        let position = monitor.position();
        let width = (EXPANDED_WIDTH * scale).round().max(1.0) as u32;
        let height = ((size.height as f64) * EXPANDED_HEIGHT_RATIO)
            .round()
            .max(1.0) as u32;
        let x = position.x + size.width as i32 - width as i32;
        let y = position.y + ((size.height as i32 - height as i32) / 2);

        let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize { width, height }));
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition { x, y }));
    }
}

pub fn register_app_shortcuts(
    app: &AppHandle,
    db: Arc<Database>,
    main_hotkey: &str,
    scratchpad_hotkey: &str,
) -> Result<(), String> {
    let main_shortcut = validate_global_hotkey(main_hotkey, "main hotkey")?;
    let (scratchpad_hotkey, scratchpad_shortcut) =
        match validate_global_hotkey(scratchpad_hotkey, "scratchpad hotkey") {
            Ok(shortcut) => (scratchpad_hotkey.to_string(), shortcut),
            Err(e) => {
                log::warn!(
                    "Invalid scratchpad hotkey {:?}: {:?}; falling back to Ctrl+Shift+S",
                    scratchpad_hotkey,
                    e
                );
                (
                    "Ctrl+Shift+S".to_string(),
                    validate_global_hotkey("Ctrl+Shift+S", "fallback scratchpad hotkey").map_err(
                        |fallback_err| format!("Invalid fallback hotkey: {:?}", fallback_err),
                    )?,
                )
            }
        };

    if main_hotkey.eq_ignore_ascii_case(&scratchpad_hotkey) {
        return Err("Main hotkey conflicts with scratchpad hotkey".to_string());
    }

    if let Err(e) = app.global_shortcut().unregister_all() {
        log::warn!("Failed to unregister existing shortcuts: {:?}", e);
    }

    let main_window = app
        .get_webview_window("main")
        .ok_or_else(|| "Main window not found".to_string())?;

    let win_clone = main_window.clone();
    let db_for_main_hotkey = db.clone();
    app.global_shortcut()
        .on_shortcut(main_shortcut, move |app_handle, _shortcut, event| {
            if event.state() == ShortcutState::Pressed {
                if win_clone.is_visible().unwrap_or(false) {
                    if win_clone.is_focused().unwrap_or(false) {
                        crate::animate_window_hide(&win_clone, None);
                    } else {
                        // Visible but unfocused means an in-process popup stole focus
                        // (WebView2's native Ctrl+F find bar is the usual culprit).
                        // Reclaim focus instead of bailing out — bailing left the
                        // hotkey dead until the user clicked the tray icon.
                        log::info!("HOTKEY: Main window visible but unfocused, reclaiming focus");
                        let _ = win_clone.set_focus();
                    }
                } else {
                    if crate::is_own_window_on_screen_foreground(app_handle) {
                        log::info!("HOTKEY: Main shortcut ignored while ClipPaste is focused");
                        return;
                    }
                    if crate::clipboard::is_foreground_app_ignored(&db_for_main_hotkey) {
                        log::info!("HOTKEY: Suppressed (foreground app is ignored)");
                        return;
                    }
                    if crate::hide_scratchpad_window(app_handle) {
                        std::thread::sleep(std::time::Duration::from_millis(60));
                    }
                    crate::clipboard::capture_prev_foreground();
                    crate::position_window_at_bottom(&win_clone);
                }
            }
        })
        .map_err(|e| format!("Failed to register hotkey: {:?}", e))?;

    let app_for_sp = app.clone();
    let db_for_sp_hotkey = db;
    app.global_shortcut()
        .on_shortcut(scratchpad_shortcut, move |_app, _shortcut, event| {
            if event.state() == ShortcutState::Pressed {
                if crate::is_own_window_on_screen_foreground(&app_for_sp) {
                    log::info!("HOTKEY: Scratchpad shortcut ignored while ClipPaste is focused");
                    return;
                }
                if crate::clipboard::is_foreground_app_ignored(&db_for_sp_hotkey) {
                    log::info!("HOTKEY: Scratchpad suppressed (foreground app is ignored)");
                    return;
                }
                if crate::hide_main_window(&app_for_sp) {
                    std::thread::sleep(std::time::Duration::from_millis(60));
                }
                crate::clipboard::capture_prev_foreground();
                match get_or_create_scratchpad_window(&app_for_sp) {
                    Ok((sp_win, created)) => {
                        let was_visible = sp_win.is_visible().unwrap_or(false);
                        crate::ensure_window_on_current_virtual_desktop(&sp_win);
                        if !was_visible {
                            position_scratchpad_for_list(&sp_win);
                        }
                        let _ = sp_win.show();
                        if created || !was_visible {
                            let _ = sp_win.set_focus();
                            let _ = sp_win.emit("scratchpad-open", ());
                        } else {
                            let _ = sp_win.emit("scratchpad-toggle", ());
                        }
                    }
                    Err(e) => log::error!("HOTKEY: Failed to toggle scratchpad: {}", e),
                }
            }
        })
        .map_err(|e| format!("Failed to register scratchpad hotkey: {:?}", e))?;

    log::info!(
        "Registered global shortcuts: main={}, scratchpad={}",
        main_hotkey,
        scratchpad_hotkey
    );
    Ok(())
}

#[tauri::command]
pub async fn register_global_shortcut(
    hotkey: String,
    window: tauri::WebviewWindow,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<(), String> {
    let app = window.app_handle();
    let scratchpad_hotkey = db
        .get_setting("scratchpad_hotkey")
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| "Ctrl+Shift+S".to_string());
    let previous_hotkey = db
        .get_setting("hotkey")
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| "Ctrl+Shift+V".to_string());

    register_app_shortcuts(app, db.inner().clone(), &hotkey, &scratchpad_hotkey)?;
    if let Err(e) = save_setting_value(&db.pool, "hotkey", &hotkey).await {
        let _ = register_app_shortcuts(
            app,
            db.inner().clone(),
            &previous_hotkey,
            &scratchpad_hotkey,
        );
        return Err(e);
    }
    crate::clipboard::load_settings_cache(&db.pool).await;

    Ok(())
}

#[tauri::command]
pub async fn add_ignored_app(
    app_name: String,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<(), String> {
    db.add_ignored_app(&app_name)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn remove_ignored_app(
    app_name: String,
    db: tauri::State<'_, Arc<Database>>,
) -> Result<(), String> {
    db.remove_ignored_app(&app_name)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_ignored_apps(db: tauri::State<'_, Arc<Database>>) -> Result<Vec<String>, String> {
    db.get_ignored_apps().await.map_err(|e| e.to_string())
}

/// Waits `delay_ms` (capped at 10s) then reads the current foreground window and returns
/// its app display name + exe filename. Used by the "target app" eyedropper in settings so
/// the user can pick an app to block without having to type the exe name.
#[tauri::command]
pub async fn pick_foreground_app(delay_ms: Option<u64>) -> Result<PickedApp, String> {
    let delay = delay_ms.unwrap_or(3000).min(10_000);
    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    crate::clipboard::get_foreground_app_info()
        .ok_or_else(|| "Could not read foreground app".to_string())
}

#[derive(serde::Serialize)]
pub struct PickedApp {
    pub app_name: Option<String>,
    pub exe_name: Option<String>,
    pub full_path: Option<String>,
}
