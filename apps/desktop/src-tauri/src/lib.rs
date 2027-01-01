pub mod commands;
pub mod db;
pub mod defuddle;
pub mod ingest;
pub mod media;
pub mod models;
pub mod picgo;
pub mod rss;
pub mod tokenizer;
pub mod url_norm;

use commands::AppState;
use db::Database;
use ingest::{start_ingest_server, DEFAULT_INGEST_PORT};
use media::{is_valid_sha256_hex, read_cached_media_bytes, MediaCacheQueue};
use models::{IngestServerStatus, EVENT_WINDOW_HIDDEN, EVENT_WINDOW_SHOWN};
use rss::RssService;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, WindowEvent};

#[cfg(any(target_os = "macos", test))]
const MACOS_TRAY_PNG: &[u8] = include_bytes!("../icons/tray-macos.png");

fn resolve_data_dir(app: &tauri::App) -> Result<PathBuf, String> {
    if let Ok(custom) = std::env::var("KUU_DATA_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    app.path()
        .app_data_dir()
        .map_err(|e| format!("Failed resolving app data dir: {e}"))
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        let _ = app.emit(EVENT_WINDOW_SHOWN, ());
    }
}

pub(crate) fn parse_kuu_media_uri(uri: &tauri::http::Uri) -> Option<(String, String)> {
    if uri.scheme_str() != Some("kuu-media") {
        return None;
    }
    if uri.authority().map(|a| a.as_str()) != Some("localhost") {
        return None;
    }
    if uri.query().is_some() {
        return None;
    }
    // Strip exactly ONE mandatory leading slash — rejects "//preview/..."
    let rest = uri.path().strip_prefix('/')?;
    let mut parts = rest.split('/');
    let variant = parts.next()?;
    let sha256 = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if variant != "preview" && variant != "original" {
        return None;
    }
    if !is_valid_sha256_hex(sha256) {
        return None;
    }
    Some((variant.to_string(), sha256.to_string()))
}

async fn media_response(
    db: Option<Database>,
    uri: &tauri::http::Uri,
) -> tauri::http::Response<Vec<u8>> {
    let response = tauri::http::Response::builder().header("Cache-Control", "no-store");
    let Some((variant, sha)) = parse_kuu_media_uri(uri) else {
        return response.status(400).body(Vec::new()).unwrap();
    };
    let Some(db) = db else {
        return response.status(503).body(Vec::new()).unwrap();
    };
    match db.can_read_media(sha.clone()).await {
        Ok(true) => {}
        Ok(false) => return response.status(404).body(Vec::new()).unwrap(),
        Err(_) => return response.status(503).body(Vec::new()).unwrap(),
    }
    // Release the pooled reader before disk I/O.
    match tokio::task::spawn_blocking(move || {
        read_cached_media_bytes(db.media_root(), &variant, &sha)
    })
    .await
    {
        Ok(Ok((bytes, mime))) => response.header("Content-Type", mime).body(bytes).unwrap(),
        _ => response.status(404).body(Vec::new()).unwrap(),
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let media_db_slot: Arc<std::sync::OnceLock<Database>> = Arc::new(std::sync::OnceLock::new());
    let media_db_for_proto = media_db_slot.clone();

    // Keep Tauri's complete macOS menu and AppKit responder chain (including
    // Edit selectors and performClose:). The tray has its own independent menu.
    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = builder.enable_macos_default_menu(true);
    let app = builder
        .register_asynchronous_uri_scheme_protocol("kuu-media", move |_ctx, request, responder| {
            let db = media_db_for_proto.get().cloned();
            tauri::async_runtime::spawn(async move {
                responder.respond(media_response(db, request.uri()).await);
            });
        })
        .setup(move |app| {
            let data_dir = resolve_data_dir(app)?;
            let db = Database::open(&data_dir)?;

            media_db_slot.set(db.clone()).map_err(|_| "Media store already initialized")?;

            let port = std::env::var("KUU_INGEST_PORT")
                .ok()
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(DEFAULT_INGEST_PORT);

            let handle_for_init = app.handle().clone();
            let db_for_init = db.clone();
            let data_dir_for_init = data_dir.clone();

            let (media_queue, rss_service, ingest_status, ingest_token) =
                tauri::async_runtime::block_on(async move {
                    // Initialize dual-priority media worker pool and RSS scheduler independently
                    // of whether the local clip ingest TCP port binds cleanly.
                    let media_queue =
                        MediaCacheQueue::new(db_for_init.clone(), Some(handle_for_init.clone()));
                    let rss_service = RssService::new(
                        db_for_init.clone(),
                        media_queue.clone(),
                        Some(handle_for_init.clone()),
                    );
                    rss_service.spawn_scheduler();
                    let maintenance = db_for_init.clone();
                    let notify = handle_for_init.clone();
                    tokio::spawn(async move {
                        loop {
                            match maintenance.cleanup_trash().await {
                                Ok(n) if n > 0 => {
                                    let _ = notify.emit("kuu://trash-changed", ());
                                }
                                Err(e) => eprintln!("[kuu] 回收站清理失败 {e}"),
                                _ => {}
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(900)).await;
                        }
                    });

                    let (ingest_status, ingest_token) = match start_ingest_server(
                        db_for_init,
                        media_queue.clone(),
                        &data_dir_for_init,
                        port,
                        Some(handle_for_init),
                    )
                    .await
                    {
                        Ok((status, token)) => (status, token),
                        Err(err) => {
                            eprintln!("[kuu] Ingest server failed to bind: {err}");
                            (
                                IngestServerStatus {
                                    running: false,
                                    bind_addr: format!("http://127.0.0.1:{port}"),
                                    token_preview: "unavailable".to_string(),
                                },
                                Arc::new(String::new()),
                            )
                        }
                    };

                    (media_queue, rss_service, ingest_status, ingest_token)
                });

            app.manage(AppState {
                db,
                rss: rss_service,
                media_queue,
                ingest_status: Arc::new(ingest_status),
                ingest_token,
            });

            let open_item = MenuItem::with_id(app, "open", "打开 Kuu", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 Kuu", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::with_id("kuu-tray")
                .menu(&menu)
                .tooltip("Kuu")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show_main_window(app),
                    "quit" => {
                        if let Some(state) = app.try_state::<AppState>() {
                            state.rss.shutdown_blocking();
                        }
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });

            #[cfg(target_os = "macos")]
            let tray_png = MACOS_TRAY_PNG;
            #[cfg(not(target_os = "macos"))]
            let tray_png = include_bytes!("../icons/tray.png");

            if let Ok(tray_icon) = tauri::image::Image::from_bytes(tray_png) {
                // Tauri uses the alpha mask on macOS and the original colors elsewhere.
                tray_builder = tray_builder.icon_templated(tray_icon);
            } else if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }
            let _ = tray_builder.build(app)?;

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
                let _ = window.app_handle().emit(EVENT_WINDOW_HIDDEN, ());
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_articles,
            commands::get_article,
            commands::get_article_media,
            commands::create_clip,
            commands::update_article,
            commands::delete_article,
            commands::delete_preview,
            commands::create_local_backup,
            commands::export_article_markdown,
            commands::reveal_export_artifact,
            commands::list_trashed_articles,
            commands::restore_article,
            commands::empty_trash,
            commands::purge_article,
            commands::get_article_metadata,
            commands::list_highlights,
            commands::create_highlight,
            commands::update_highlight,
            commands::delete_highlight,
            commands::get_settings,
            commands::update_settings,
            commands::get_ingest_status,
            commands::copy_ingest_token,
            commands::clear_clipboard,
            commands::open_external_url,
            commands::check_picgo,
            #[cfg(debug_assertions)]
            commands::seed_stress_dataset,
            #[cfg(debug_assertions)]
            commands::clear_stress_dataset,
            #[cfg(debug_assertions)]
            commands::run_fts_benchmark,
            #[cfg(debug_assertions)]
            commands::run_write_burst_benchmark,
            commands::list_feeds,
            commands::get_rss_stats,
            commands::add_feed,
            commands::update_feed,
            commands::delete_feed,
            commands::refresh_feed,
            commands::refresh_all_feeds,
            commands::fetch_article_full_text,
            commands::fetch_article_full_text_auto,
            commands::import_opml,
            commands::export_opml,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Kuu application");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = &event {
            if let Some(state) = app_handle.try_state::<AppState>() {
                state.rss.shutdown_blocking();
            }
        } else if let tauri::RunEvent::ExitRequested { .. } = &event {
            if let Some(state) = app_handle.try_state::<AppState>() {
                state.rss.request_shutdown();
            }
        }
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            show_main_window(app_handle);
        }
        let _ = (app_handle, event);
    });
}

#[cfg(test)]
mod tests {
    use super::parse_kuu_media_uri;

    #[test]
    fn macos_tray_template_is_44px_black_with_transparency() {
        let icon = tauri::image::Image::from_bytes(super::MACOS_TRAY_PNG).unwrap();
        assert_eq!((icon.width(), icon.height()), (44, 44));
        assert_eq!(icon.rgba().len(), 44 * 44 * 4);
        let pixels = icon.rgba().chunks_exact(4);
        assert!(pixels.clone().any(|p| p[3] == 0));
        assert!(pixels.clone().any(|p| p[3] > 0));
        for pixel in pixels.filter(|p| p[3] > 0) {
            assert_eq!(&pixel[..3], &[0, 0, 0]);
        }
    }

    #[test]
    fn validates_kuu_media_uri_strictly() {
        let valid_hash = "a".repeat(64);
        let ok_uri: tauri::http::Uri = format!("kuu-media://localhost/preview/{valid_hash}")
            .parse()
            .unwrap();
        assert_eq!(
            parse_kuu_media_uri(&ok_uri),
            Some(("preview".to_string(), valid_hash.clone()))
        );

        let bad_cases = [
            format!("kuu-media://localhost//preview/{valid_hash}"),
            format!("kuu-media://localhost:8080/preview/{valid_hash}"),
            format!("kuu-media://evil.example/preview/{valid_hash}"),
            format!("kuu-media://localhost/preview/{valid_hash}?cache=1"),
            format!("kuu-media://localhost/preview/{valid_hash}/extra"),
            format!("kuu-media://localhost/other/{valid_hash}"),
            "kuu-media://localhost/preview/not-a-sha256".to_string(),
        ];
        for raw in bad_cases {
            let uri: tauri::http::Uri = raw.parse().unwrap();
            assert!(
                parse_kuu_media_uri(&uri).is_none(),
                "Expected non-canonical URI to be rejected: {raw}"
            );
        }
    }
}
