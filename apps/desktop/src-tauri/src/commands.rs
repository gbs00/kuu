use crate::db::export::{self, Artifact};
use crate::db::Database;
#[cfg(debug_assertions)]
use crate::models::{FtsBenchResult, StressSeedResult, WriteBurstResult};
use crate::media::{
    ImageJob, MediaCacheQueue, MediaJobKind,
};
use crate::models::{
    AddFeedInput, AddFeedResponse, ArticleDetail, ArticleListPage, ArticleListQuery,
    ArticleMediaResponse, ClipPayload, ClipResponse, CreateHighlightInput, FeedItem,
    FeedRefreshResult, FullTextFetchResult, HighlightItem, HighlightListPage,
    HighlightListQuery, IngestServerStatus, OpmlImportResult, PicGoHealthStatus, ReaderSettings,
    RssStats, UpdateArticlePatch, UpdateFeedPatch, UpdateHighlightInput,
};
use crate::picgo::check_picgo_health;
use crate::rss::RssService;
use crate::{db::lifecycle::TrashItem, models::generation::parse};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use tauri::{Emitter, Manager, State};

pub struct AppState {
    pub db: Database,
    pub rss: RssService,
    pub media_queue: MediaCacheQueue,
    pub ingest_status: Arc<IngestServerStatus>,
    /// Stored strictly in Rust memory — NEVER returned over IPC to WebView JS.
    pub ingest_token: Arc<String>,
}

fn write_system_clipboard(text: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("/usr/bin/pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed launching pbcopy: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| format!("Failed writing to pbcopy: {e}"))?;
        }
        let status = child
            .wait()
            .map_err(|e| format!("pbcopy wait failed: {e}"))?;
        if !status.success() {
            return Err("pbcopy exited with non-zero status".to_string());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
        Err("System clipboard command only supported on macOS".to_string())
    }
}

fn validate_external_open_url(raw: &str) -> Result<String, String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("外部链接包含非法控制字符".to_string());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > crate::media::MAX_URL_BYTES {
        return Err("无效的外部链接长度".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("无效的链接地址：{e}"))?;
    if crate::url_norm::is_internal_source(&parsed) {
        return Err("不能打开内部剪存地址".into());
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("仅允许在系统浏览器打开 http / https 链接".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("链接缺少有效主机名".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("拒绝打开包含内嵌凭据的链接".to_string());
    }
    let normalized = parsed.to_string();
    if normalized.len() > crate::media::MAX_URL_BYTES {
        return Err("无效的外部链接长度".to_string());
    }
    Ok(normalized)
}

fn open_url_in_system_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("/usr/bin/open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("启动系统浏览器失败：{e}"))?;
        if !status.success() {
            return Err("系统浏览器未能打开该链接".to_string());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = url;
        Err("System browser open command only supported on macOS".to_string())
    }
}

#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    let validated = validate_external_open_url(&url)?;
    tokio::task::spawn_blocking(move || open_url_in_system_browser(&validated))
        .await
        .map_err(|e| format!("打开外部链接任务失败：{e}"))?
}

#[tauri::command]
pub async fn list_articles(
    state: State<'_, AppState>,
    query: ArticleListQuery,
) -> Result<ArticleListPage, String> {
    state.db.list_articles(query).await
}

#[tauri::command]
pub async fn get_article(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<ArticleDetail>, String> {
    state.db.get_article(id).await
}

#[tauri::command]
pub async fn get_article_media(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<ArticleMediaResponse>, String> {
    state.db.get_article_media(id).await
}

#[tauri::command]
pub async fn create_clip(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    payload: ClipPayload,
) -> Result<ClipResponse, String> {
    let res = state
        .db
        .upsert_clip(crate::db::ClipOrigin::Manual, payload)
        .await?;
    if res.deduplicated {
        let _ = app.emit(
            crate::models::EVENT_ARTICLE_METADATA_UPDATED,
            res.article.summary.metadata_event(),
        );
    }
    if !res.queue_urls.is_empty() {
        let _ = state.media_queue.enqueue_clip(ImageJob {
            expected_trash_generation: res.article.summary.trash_generation,
            article_id: res.article.summary.id.clone(),
            expected_content_revision: res.article.summary.content_revision,
            urls: res.queue_urls.clone(),
            kind: if res.deduplicated {
                MediaJobKind::ManualRetry
            } else {
                MediaJobKind::Manual
            },
        });
    }
    Ok(res)
}

#[tauri::command]
pub async fn update_article(
    expected_trash_generation: String,
    state: State<'_, AppState>,
    id: String,
    patch: UpdateArticlePatch,
) -> Result<ArticleDetail, String> {
    state
        .db
        .update_article(parse(&expected_trash_generation)?, id, patch)
        .await
}

#[tauri::command]
pub async fn delete_preview(
    state: State<'_, AppState>,
    id: String,
    expected_trash_generation: String,
) -> Result<TrashItem, String> {
    state
        .db
        .delete_preview(id, parse(&expected_trash_generation)?)
        .await
}
#[tauri::command]
pub async fn get_article_metadata(
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<serde_json::Value>, String> {
    state.db.metadata(id).await
}
#[tauri::command]
pub async fn list_trashed_articles(
    state: State<'_, AppState>,
    cursor: Option<(i64, String)>,
) -> Result<Vec<TrashItem>, String> {
    state.db.trash_page(cursor, None).await
}
#[tauri::command]
pub async fn delete_article(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    item: TrashItem,
) -> Result<TrashItem, String> {
    let out = state.db.delete_article(item).await?;
    let _ = app.emit("kuu://trash-changed", ());
    Ok(out)
}
#[tauri::command]
pub async fn restore_article(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
    expected_trash_generation: String,
) -> Result<(), String> {
    state
        .db
        .restore(id, parse(&expected_trash_generation)?)
        .await?;
    let _ = app.emit("kuu://trash-changed", ());
    Ok(())
}
#[tauri::command]
pub async fn empty_trash(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    items: Vec<TrashItem>,
) -> Result<usize, String> {
    let n = state.db.purge(items, false).await?;
    let _ = app.emit("kuu://trash-changed", ());
    Ok(n)
}
#[tauri::command]
pub async fn purge_article(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    item: TrashItem,
) -> Result<usize, String> {
    empty_trash(app, state, vec![item]).await
}

#[tauri::command]
pub async fn list_highlights(
    state: State<'_, AppState>,
    query: HighlightListQuery,
) -> Result<HighlightListPage, String> {
    state.db.list_highlights(query).await
}

#[tauri::command]
pub async fn create_highlight(
    expected_trash_generation: String,
    state: State<'_, AppState>,
    input: CreateHighlightInput,
) -> Result<HighlightItem, String> {
    state
        .db
        .create_highlight(parse(&expected_trash_generation)?, input)
        .await
}

#[tauri::command]
pub async fn update_highlight(
    expected_trash_generation: String,
    state: State<'_, AppState>,
    input: UpdateHighlightInput,
) -> Result<HighlightItem, String> {
    state
        .db
        .update_highlight(parse(&expected_trash_generation)?, input)
        .await
}

#[tauri::command]
pub async fn delete_highlight(
    expected_trash_generation: String,
    state: State<'_, AppState>,
    id: String,
) -> Result<bool, String> {
    match state
        .db
        .delete_highlight(parse(&expected_trash_generation)?, id)
        .await?
    {
        true => Ok(true),
        false => Err("NotFound".into()),
    }
}

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<ReaderSettings, String> {
    state.db.get_settings().await
}

#[tauri::command]
pub async fn update_settings(
    state: State<'_, AppState>,
    patch: serde_json::Value,
) -> Result<ReaderSettings, String> {
    state.db.update_settings(patch).await
}

#[tauri::command]
pub async fn get_ingest_status(state: State<'_, AppState>) -> Result<IngestServerStatus, String> {
    Ok(state.ingest_status.as_ref().clone())
}

#[tauri::command]
pub async fn copy_ingest_token(state: State<'_, AppState>) -> Result<(), String> {
    if state.ingest_token.is_empty() {
        return Err("Ingest token unavailable".to_string());
    }
    let token = state.ingest_token.clone();
    tokio::task::spawn_blocking(move || write_system_clipboard(&token))
        .await
        .map_err(|e| format!("Clipboard task failed: {e}"))?
}

#[tauri::command]
pub async fn clear_clipboard() -> Result<(), String> {
    tokio::task::spawn_blocking(|| write_system_clipboard(""))
        .await
        .map_err(|e| format!("Clear clipboard task failed: {e}"))?
}

#[tauri::command]
pub async fn check_picgo(
    state: State<'_, AppState>,
    endpoint: Option<String>,
) -> Result<PicGoHealthStatus, String> {
    let target = match endpoint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => custom.to_string(),
        None => state.db.get_settings().await?.picgo_server_url,
    };
    Ok(check_picgo_health(&target).await)
}

#[cfg(debug_assertions)]
#[tauri::command]
pub async fn seed_stress_dataset(state: State<'_, AppState>) -> Result<StressSeedResult, String> {
    state.db.seed_stress_dataset().await
}

#[cfg(debug_assertions)]
#[tauri::command]
pub async fn clear_stress_dataset(
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let removed = state.db.clear_stress_dataset().await?;
    Ok(serde_json::json!({ "removedArticles": removed }))
}

#[cfg(debug_assertions)]
#[tauri::command]
pub async fn run_fts_benchmark(state: State<'_, AppState>) -> Result<FtsBenchResult, String> {
    state.db.run_fts_benchmark().await
}

#[cfg(debug_assertions)]
#[tauri::command]
pub async fn run_write_burst_benchmark(
    state: State<'_, AppState>,
) -> Result<WriteBurstResult, String> {
    state.db.run_write_burst_benchmark().await
}

#[tauri::command]
pub async fn list_feeds(state: State<'_, AppState>) -> Result<Vec<FeedItem>, String> {
    state.db.list_feeds().await
}

#[tauri::command]
pub async fn get_rss_stats(state: State<'_, AppState>) -> Result<RssStats, String> {
    state.db.get_rss_stats().await
}

#[tauri::command]
pub async fn add_feed(
    state: State<'_, AppState>,
    input: AddFeedInput,
) -> Result<AddFeedResponse, String> {
    state.rss.add_feed(input).await
}

#[tauri::command]
pub async fn update_feed(
    state: State<'_, AppState>,
    id: String,
    patch: UpdateFeedPatch,
) -> Result<FeedItem, String> {
    let (updated, enabled_full_text_now) = state
        .db
        .update_feed_with_transition(id.clone(), patch)
        .await?;
    if enabled_full_text_now {
        state.rss.clear_attempted_auto_fulltext(&id);
    }
    Ok(updated)
}

#[tauri::command]
pub async fn delete_feed(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let _ = state.db.delete_feed(id).await?;
    Ok(())
}

#[tauri::command]
pub async fn refresh_feed(
    state: State<'_, AppState>,
    id: String,
) -> Result<FeedRefreshResult, String> {
    state.rss.refresh_feed(id).await
}

#[tauri::command]
pub async fn refresh_all_feeds(
    state: State<'_, AppState>,
) -> Result<Vec<FeedRefreshResult>, String> {
    state.rss.refresh_all_feeds().await
}

#[tauri::command]
pub async fn fetch_article_full_text(
    expected_trash_generation: String,
    state: State<'_, AppState>,
    id: String,
    expected_content_revision: i64,
) -> Result<FullTextFetchResult, String> {
    state
        .rss
        .fetch_article_full_text(
            parse(&expected_trash_generation)?,
            id,
            expected_content_revision,
        )
        .await
}

#[tauri::command]
pub async fn fetch_article_full_text_auto(
    expected_trash_generation: String,
    state: State<'_, AppState>,
    id: String,
    expected_content_revision: i64,
) -> Result<FullTextFetchResult, String> {
    state
        .rss
        .fetch_article_full_text_auto_for_reader(
            parse(&expected_trash_generation)?,
            id,
            expected_content_revision,
        )
        .await
}

#[tauri::command]
pub async fn import_opml(
    state: State<'_, AppState>,
    xml_content: String,
) -> Result<OpmlImportResult, String> {
    state.rss.import_opml(xml_content).await
}

#[tauri::command]
pub async fn export_opml(state: State<'_, AppState>) -> Result<String, String> {
    state.rss.export_opml().await
}

#[cfg(test)]
mod tests {
    use super::validate_external_open_url;

    #[test]
    fn validates_external_open_url_strictly() {
        assert_eq!(
            validate_external_open_url("  https://shaonan.blog/posts/demo?a=1#top  ").unwrap(),
            "https://shaonan.blog/posts/demo?a=1#top"
        );
        assert_eq!(
            validate_external_open_url("http://blog.youxu.info/feed.xml").unwrap(),
            "http://blog.youxu.info/feed.xml"
        );

        let rejected = [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "kuu-local:manual/id",
            "https://NOTES.KUU.local./12345/?utm_campaign=abc",
            "smb://127.0.0.1/share",
            "mailto:test@example.com",
            "-a Safari https://example.com",
            "https://user:pass@example.com/secret",
            "https://example.com/a\nb",
            "\nhttps://example.com/leading-newline",
            &format!("https://example.com/{}", "a".repeat(2100)),
            &format!("https://example.com/{}", "中".repeat(300)),
        ];
        for bad in rejected {
            assert!(
                validate_external_open_url(bad).is_err(),
                "Expected URL to be rejected: {bad}"
            );
        }
    }
}

#[tauri::command]
pub async fn export_article_markdown(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
    expected_trash_generation: String,
    content_revision: i64,
) -> Result<Artifact, String> {
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let db = state.db.clone();
    let g = parse(&expected_trash_generation)?;
    tokio::task::spawn_blocking(move || {
        export::markdown(&db, &dir, &id, g, content_revision).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn reveal_export_artifact(artifact_id: String) -> Result<(), String> {
    let target = export::resolve(&artifact_id).map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    if tokio::process::Command::new("/usr/bin/open")
        .arg("-R")
        .arg(&target)
        .status()
        .await
        .map_err(|e| e.to_string())?
        .success()
    {
        return Ok(());
    }
    let _ = target;
    Err("无法在访达中定位文件".into())
}

#[tauri::command]
pub async fn create_local_backup(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Artifact, String> {
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        crate::db::backup::backup(&db, &dir).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}
