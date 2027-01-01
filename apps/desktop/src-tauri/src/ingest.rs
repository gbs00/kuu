use crate::db::Database;
use crate::media::{EnqueueResult, ImageJob, MediaCacheQueue, MediaJobKind};
use crate::models::{ClipPayload, IngestServerStatus, EVENT_ARTICLE_CLIPPED};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tauri::{AppHandle, Emitter};
use tokio::net::TcpListener;
use tower_http::cors::{AllowOrigin, CorsLayer};

pub const DEFAULT_INGEST_PORT: u16 = 24781;
const MAX_CLIP_BODY_BYTES: usize = 10 * 1024 * 1024;
const MAX_CHECK_BODY_BYTES: usize = 16 * 1024;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const AUTH_RATE_LIMIT_MAX: usize = 60;
const UNAUTH_RATE_LIMIT_MAX: usize = 20;

struct RateLimiter {
    timestamps: Mutex<VecDeque<Instant>>,
    max_requests: usize,
    window: Duration,
}

impl RateLimiter {
    fn new(max_requests: usize, window: Duration) -> Self {
        Self {
            timestamps: Mutex::new(VecDeque::with_capacity(max_requests)),
            max_requests,
            window,
        }
    }

    fn allow(&self) -> bool {
        let now = Instant::now();
        let Ok(mut guard) = self.timestamps.lock() else {
            return false;
        };
        while let Some(&front) = guard.front() {
            if now.duration_since(front) > self.window {
                guard.pop_front();
            } else {
                break;
            }
        }
        if guard.len() >= self.max_requests {
            return false;
        }
        guard.push_back(now);
        true
    }
}

#[derive(Clone)]
pub struct IngestState {
    pub db: Database,
    token: Arc<String>,
    pub bind_addr: Arc<String>,
    media_queue: MediaCacheQueue,
    auth_limiter: Arc<RateLimiter>,
    unauth_limiter: Arc<RateLimiter>,
    pub app_handle: Option<AppHandle>,
}

#[derive(Debug, Deserialize)]
struct CheckUrlRequest {
    url: String,
}

#[derive(Debug, Serialize)]
struct CheckUrlResponse {
    exists: bool,
    article_id: Option<String>,
    title: Option<String>,
    status: Option<String>,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    ok: bool,
    app: &'static str,
    version: &'static str,
}

#[derive(Debug, Serialize)]
struct ApiError {
    ok: bool,
    error: String,
}

pub fn load_or_create_token(data_dir: &Path) -> Result<String, String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("mkdir data_dir failed: {e}"))?;
    let token_path = data_dir.join("ingest-token");

    if token_path.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(&token_path)
                .map_err(|e| format!("Stat ingest token failed: {e}"))?;
            let mode = meta.permissions().mode() & 0o777;
            if mode != 0o600 {
                fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600))
                    .map_err(|e| format!("Enforce 0600 permissions on ingest token failed: {e}"))?;
            }
        }
        let raw = fs::read_to_string(&token_path)
            .map_err(|e| format!("Read ingest token failed: {e}"))?;
        let trimmed = raw.trim().to_string();
        if trimmed.len() >= 32 {
            return Ok(trimmed);
        }
    }

    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token = hex::encode(bytes);

    // Atomic create_new(true) + 0600 temp file + rename eliminates TOCTOU permission & truncation races
    let mut tmp_rand = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut tmp_rand);
    let tmp_path = data_dir.join(format!(".ingest-token.{}.tmp", hex::encode(tmp_rand)));

    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp_path)
        .map_err(|e| format!("Create temp ingest token file failed: {e}"))?;
    file.write_all(token.as_bytes())
        .map_err(|e| format!("Write ingest token failed: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("Sync ingest token failed: {e}"))?;
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("Set 0600 permissions on temp ingest token failed: {e}"))?;
    }

    // Exclusive atomic publish via hard_link + unlink temp: if two instances race on first boot,
    // the loser sees AlreadyExists and reads the winner's published token instead of overwriting it!
    match fs::hard_link(&tmp_path, &token_path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(token)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            let existing = fs::read_to_string(&token_path)
                .map_err(|e| format!("Read winning ingest token failed: {e}"))?;
            let trimmed = existing.trim().to_string();
            if trimmed.len() >= 32 {
                Ok(trimmed)
            } else {
                Err("Existing ingest token is invalid".to_string())
            }
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(format!("Atomic exclusive publish of ingest token failed: {err}"))
        }
    }
}

pub fn mask_token(token: &str) -> String {
    if token.len() <= 10 {
        return "********".to_string();
    }
    format!("{}••••{}", &token[..6], &token[token.len() - 4..])
}

fn verify_token(headers: &HeaderMap, expected: &str) -> bool {
    let provided = headers
        .get("x-kuu-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if provided.len() != expected.len() || provided.is_empty() {
        return false;
    }
    bool::from(provided.as_bytes().ct_eq(expected.as_bytes()))
}

fn is_allowed_origin(origin: &HeaderValue) -> bool {
    let Ok(s) = origin.to_str() else {
        return false;
    };
    if s == "tauri://localhost" || s == "http://tauri.localhost" {
        return true;
    }
    if cfg!(debug_assertions) && s == "http://127.0.0.1:1420" {
        return true;
    }
    // Optional explicit extension origin allowlist via KUU_ALLOWED_EXTENSION_ORIGIN
    if let Ok(explicit) = std::env::var("KUU_ALLOWED_EXTENSION_ORIGIN") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return s == trimmed;
        }
    }
    // Unpacked Edge/Chrome MV3 extensions use chrome-extension:// or extension://
    s.starts_with("chrome-extension://")
        || s.starts_with("moz-extension://")
        || s.starts_with("extension://")
}

/// Pre-body authentication + isolated rate-limit middleware:
/// Unauthorized requests consume ONLY the separate unauth bucket so they can never starve the legitimate extension.
async fn require_auth_and_rate_limit(
    State(state): State<IngestState>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() == Method::OPTIONS {
        return next.run(request).await;
    }

    if !verify_token(request.headers(), &state.token) {
        if !state.unauth_limiter.allow() {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(ApiError {
                    ok: false,
                    error: "Too many unauthorized attempts".to_string(),
                }),
            )
                .into_response();
        }
        return (
            StatusCode::UNAUTHORIZED,
            Json(ApiError {
                ok: false,
                error: "Invalid or missing X-Kuu-Token".to_string(),
            }),
        )
            .into_response();
    }

    if !state.auth_limiter.allow() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(ApiError {
                ok: false,
                error: "Rate limit exceeded; please slow down".to_string(),
            }),
        )
            .into_response();
    }

    next.run(request).await
}

pub fn build_ingest_router(state: IngestState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _| is_allowed_origin(origin)))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            axum::http::header::CONTENT_TYPE,
            axum::http::header::HeaderName::from_static("x-kuu-token"),
        ]);

    let check_route = Router::new()
        .route("/api/check-url", post(handle_check_url))
        .layer(DefaultBodyLimit::max(MAX_CHECK_BODY_BYTES));

    let clip_route = Router::new()
        .route("/api/clip", post(handle_clip))
        .layer(DefaultBodyLimit::max(MAX_CLIP_BODY_BYTES));

    let protected = Router::new()
        .merge(check_route)
        .merge(clip_route)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_auth_and_rate_limit,
        ));

    Router::new()
        .route("/health", get(handle_health))
        .merge(protected)
        .layer(cors)
        .with_state(state)
}

async fn handle_health() -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: true,
        app: "Kuu",
        version: env!("CARGO_PKG_VERSION"),
    })
}

async fn handle_check_url(
    State(state): State<IngestState>,
    Json(req): Json<CheckUrlRequest>,
) -> Result<Json<CheckUrlResponse>, (StatusCode, Json<ApiError>)> {
    match state.db.check_url_exists(&req.url).await {
        Ok(Some((id, title, status))) => Ok(Json(CheckUrlResponse {
            exists: true,
            article_id: Some(id),
            title: Some(title),
            status: Some(status),
        })),
        Ok(None) => Ok(Json(CheckUrlResponse {
            exists: false,
            article_id: None,
            title: None,
            status: None,
        })),
        Err(e) => Err((
            StatusCode::BAD_REQUEST,
            Json(ApiError {
                ok: false,
                error: e,
            }),
        )),
    }
}

async fn handle_clip(
    State(state): State<IngestState>,
    Json(payload): Json<ClipPayload>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ApiError>)> {
    let clip_res = state
        .db
        .upsert_clip(crate::db::ClipOrigin::Browser, payload)
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(ApiError {
                    ok: false,
                    error: e,
                }),
            )
        })?;

    let article_id = clip_res.article.summary.id.clone();

    if let Some(handle) = &state.app_handle {
        let _ = handle.emit(
            if clip_res.deduplicated {
                crate::models::EVENT_ARTICLE_METADATA_UPDATED
            } else {
                EVENT_ARTICLE_CLIPPED
            },
            clip_res.article.summary.metadata_event(),
        );
    }

    // Bounded high-priority clip media queue — carries expected_content_revision to prevent stale attaches
    let mut media_queue_full = false;
    if !clip_res.queue_urls.is_empty() {
        match state.media_queue.enqueue_clip(ImageJob {
            expected_trash_generation: clip_res.article.summary.trash_generation,
            article_id: article_id.clone(),
            expected_content_revision: clip_res.article.summary.content_revision,
            urls: clip_res.queue_urls.clone(),
            kind: if clip_res.deduplicated {
                MediaJobKind::ManualRetry
            } else {
                MediaJobKind::Manual
            },
        }) {
            EnqueueResult::Enqueued | EnqueueResult::AlreadyInFlight => {}
            EnqueueResult::BudgetExhausted | EnqueueResult::QueueFull | EnqueueResult::Closed => {
                media_queue_full = true;
                eprintln!("[kuu] Image caching queue full for article {article_id}");
            }
        }
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "articleId": clip_res.article.summary.id,"trashGeneration":clip_res.article.summary.trash_generation.to_string(),
        "deduplicated": clip_res.deduplicated,
        "preservedUserEdits": clip_res.preserved_user_edits,
        "mediaQueueFull": media_queue_full,
        "title": clip_res.article.summary.title
    })))
}

pub async fn start_ingest_server(
    db: Database,
    media_queue: MediaCacheQueue,
    data_dir: &Path,
    port: u16,
    app_handle: Option<AppHandle>,
) -> Result<(IngestServerStatus, Arc<String>), String> {
    let token = Arc::new(load_or_create_token(data_dir)?);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("Failed binding local ingest server on {addr}: {e}"))?;
    let actual_addr = listener
        .local_addr()
        .map_err(|e| format!("Failed reading bound addr: {e}"))?;

    let state = IngestState {
        db,
        token: token.clone(),
        bind_addr: Arc::new(format!("http://{actual_addr}")),
        media_queue,
        auth_limiter: Arc::new(RateLimiter::new(AUTH_RATE_LIMIT_MAX, RATE_LIMIT_WINDOW)),
        unauth_limiter: Arc::new(RateLimiter::new(UNAUTH_RATE_LIMIT_MAX, RATE_LIMIT_WINDOW)),
        app_handle,
    };

    let router = build_ingest_router(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let status = IngestServerStatus {
        running: true,
        bind_addr: state.bind_addr.as_ref().clone(),
        token_preview: mask_token(&token),
    };

    Ok((status, token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        ArticleContentUpdatedPayload, ArticleEventPayload, FeedRefreshedPayload, RssStats,
        EVENT_ARTICLE_CONTENT_UPDATED, EVENT_ARTICLE_MEDIA_READY, EVENT_FEED_REFRESHED,
    };

    #[tokio::test]
    async fn ingest_server_rejects_unauth_before_body_and_deduplicates_clips() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let media_queue = MediaCacheQueue::new(db.clone(), None);
        let (status, token) = start_ingest_server(db.clone(), media_queue, dir.path(), 0, None)
            .await
            .unwrap();
        let client = reqwest::Client::new();

        // 1. Health endpoint works without auth
        let health: serde_json::Value = client
            .get(format!("{}/health", status.bind_addr))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["ok"], true);
        assert_eq!(health["app"], "Kuu");

        // 2. Rejects unauthorized malformed JSON with 401 BEFORE JSON body extraction!
        let unauth = client
            .post(format!("{}/api/clip", status.bind_addr))
            .header("Content-Type", "application/json")
            .body("NOT EVEN VALID JSON{{{")
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 3. Accepts valid token & deduplicates on second clip
        let first: serde_json::Value = client
            .post(format!("{}/api/clip", status.bind_addr))
            .header("X-Kuu-Token", token.as_str())
            .json(&serde_json::json!({
                "url": "https://example.com/zen/?utm_source=edge",
                "title": "禅意剪存测试",
                "contentMarkdown": "第一版正文"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(first["ok"], true);
        assert_eq!(first["deduplicated"], false);

        for (extra, valid) in [
            (serde_json::json!({"sourceType":"clip"}), true),
            (serde_json::json!({"sourceType":"rss"}), false),
            (serde_json::json!({"sourceType":"manual"}), false),
            (serde_json::json!({"forceOverwrite":true}), false),
            (
                serde_json::json!({"url":"https://NOTES.kuu.local/12345/?utm_source=x"}),
                false,
            ),
        ] {
            let mut payload = serde_json::json!({
                "url":"https://example.com/zen/?utm_source=edge",
                "title":"替换标题", "contentMarkdown":"第二版正文"
            });
            payload
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let response = client
                .post(format!("{}/api/clip", status.bind_addr))
                .header("X-Kuu-Token", token.as_str())
                .json(&payload)
                .send()
                .await
                .unwrap();
            if valid {
                let result: serde_json::Value = response.json().await.unwrap();
                assert_eq!(result["articleId"], first["articleId"]);
                assert_eq!(result["deduplicated"], true);
                assert_eq!(result["title"], "禅意剪存测试");
            } else {
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            }
        }
        let check: serde_json::Value = client
            .post(format!("{}/api/check-url", status.bind_addr))
            .header("X-Kuu-Token", token.as_str())
            .json(&serde_json::json!({ "url": "https://example.com/zen" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(check["exists"], true);
        let id = first["articleId"].as_str().unwrap().to_owned();
        let preview = db.delete_preview(id.clone(), 0).await.unwrap();
        let old = db.delete_article(preview).await.unwrap();
        let url = "https://example.com/zen";
        for (route, body) in [
            ("check-url", serde_json::json!({"url":url})),
            (
                "clip",
                serde_json::json!({"url":url,"title":"新文","contentMarkdown":"另一份正文","trashGeneration":"99","trashedAt":1,"isStress":true}),
            ),
        ] {
            let reply: serde_json::Value = client
                .post(format!("{}/api/{route}", status.bind_addr))
                .header("X-Kuu-Token", token.as_str())
                .json(&body)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if route == "check-url" {
                assert_eq!(reply["exists"], false)
            } else {
                assert_eq!(reply["deduplicated"], false);
                assert_ne!(reply["articleId"], id);
                assert_eq!(reply["trashGeneration"], "0");
                assert!(db
                    .get_article(reply["articleId"].as_str().unwrap().into())
                    .await
                    .unwrap()
                    .is_some());
            }
        }
        assert_eq!(db.trash_page(None, None).await.unwrap(), [old]);
    }

    #[test]
    fn article_event_contract_matches_frontend_payload_shape() {
        assert_eq!(EVENT_ARTICLE_CLIPPED, "kuu://article-clipped");
        assert_eq!(EVENT_ARTICLE_MEDIA_READY, "kuu://article-media-ready");
        assert_eq!(
            EVENT_ARTICLE_CONTENT_UPDATED,
            "kuu://article-content-updated"
        );
        assert_eq!(EVENT_FEED_REFRESHED, "kuu://feed-refreshed");

        let payload = serde_json::to_value(ArticleEventPayload {
            trash_generation: 0,
            article_id: "art-123".to_string(),
        })
        .unwrap();
        assert_eq!(
            payload,
            serde_json::json!({ "articleId": "art-123","trashGeneration":"0" })
        );

        let content_updated = serde_json::to_value(ArticleContentUpdatedPayload {
            trash_generation: 0,
            article_id: "art-123".to_string(),
            content_revision: 2,
        })
        .unwrap();
        assert_eq!(
            content_updated,
            serde_json::json!({ "articleId": "art-123","trashGeneration":"0", "contentRevision": 2 })
        );

        let stats = serde_json::to_value(RssStats {
            total_subscribed_articles: 12,
            total_rss_articles: 15,
        })
        .unwrap();
        assert_eq!(
            stats,
            serde_json::json!({
                "totalSubscribedArticles": 12,
                "totalRssArticles": 15
            })
        );

        let feed_payload = serde_json::to_value(FeedRefreshedPayload {
            feed_id: "feed-1".to_string(),
            added_count: 3,
            linked_count: 2,
            skipped_count: 1,
            not_modified: false,
            error: None,
        })
        .unwrap();
        assert_eq!(
            feed_payload,
            serde_json::json!({
                "feedId": "feed-1",
                "addedCount": 3,
                "linkedCount": 2,
                "skippedCount": 1,
                "notModified": false,
                "error": null
            })
        );
    }
}
