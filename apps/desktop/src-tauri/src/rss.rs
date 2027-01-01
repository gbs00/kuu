use crate::db::{Database, FeedRecord, NewFeedRecord, RssIngestArticle, RssUpsertOutcome};
use crate::defuddle::{ExtractPriority, FullTextBackend};
use crate::media::{
    fetch_http_bytes_ssrf_safe, is_kuu_inline_url, is_remote_image_candidate, prepare_inline_image,
    run_media_cpu, sanitize_image_candidate_urls, validate_public_http_url, EnqueueResult,
    FullTextMedia, ImageJob, InlineBudget, MediaCacheQueue, MediaJobKind, SafeHttpOptions,
    SafeHttpResponse, KUU_INLINE_MEDIA_HOST, MAX_FULLTEXT_RAW_HTML_BYTES, MAX_HTTP_BODY_BYTES,
    MAX_IMAGE_BYTES, MAX_URL_BYTES,
};
pub use crate::media::MAX_IMAGES_PER_ARTICLE;
use crate::models::{
    AddFeedInput, AddFeedResponse, ArticleContentUpdatedPayload, FeedItem, FeedRefreshResult,
    FeedRefreshedPayload, FullTextFetchResult, OpmlImportResult, EVENT_ARTICLE_CONTENT_UPDATED,
    EVENT_FEED_REFRESHED,
};
use crate::url_norm::canonicalize_url;
use chrono::Utc;
use ego_tree::NodeRef;
use encoding_rs::Encoding;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use rand::RngCore;
use scraper::{ElementRef, Html, Node, Selector};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::Semaphore;
use url::Url;
use uuid::Uuid;

pub const MAX_XML_DEPTH: usize = 64;
pub const MAX_XML_EVENTS: usize = 120_000;
/// Streaming pre-scan upper bound for XML item/entry/outline count.
pub const MAX_XML_ITEMS: usize = 2_000;
/// Strict per-refresh conversion & persistence cap (separated from MAX_XML_ITEMS).
pub const MAX_ENTRIES_PER_REFRESH: usize = 50;
/// Cumulative Markdown output cap across all entries in a single feed refresh.
pub const MAX_TOTAL_FEED_MARKDOWN_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_OPML_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_OPML_FEEDS: usize = 500;
pub const MAX_RSS_ENTRY_HTML_BYTES: usize = 512 * 1024;
pub const MAX_FULLTEXT_HTML_BYTES: usize = 4 * 1024 * 1024;
const MAX_INLINE_DATA_IMAGES: usize = 64;
// Leave room for rejected/duplicate inline images before the final 30-slot budget.
pub(crate) const MAX_EXTRACTED_IMAGES: usize = MAX_INLINE_DATA_IMAGES + MAX_IMAGES_PER_ARTICLE;
const MAX_TOTAL_INLINE_DECODED_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_DOM_DEPTH: usize = 64;
pub const MAX_DOM_NODES: usize = 25_000;
pub const MAX_MARKDOWN_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TABLE_CELLS: usize = 2_000;
pub const MAX_IMAGES_PER_FEED_REFRESH: usize = 120;

const MAX_FEED_TITLE_CHARS: usize = 256;
const MAX_FEED_DESCRIPTION_CHARS: usize = 1024;
const MAX_AUTHOR_CHARS: usize = 256;
const MAX_OPML_FOLDER_CHARS: usize = 128;

const GLOBAL_REFRESH_CONCURRENCY: usize = 4;
const GLOBAL_PARSE_CONCURRENCY: usize = 4;
const AUTO_FULLTEXT_MAX_PER_REFRESH: usize = 6;
const FEED_ACCEPT_HEADER: &str =
    "application/rss+xml, application/atom+xml, application/feed+json, application/xml, text/xml;q=0.9, text/html;q=0.7, */*;q=0.5";
const HTML_ACCEPT_HEADER: &str = "text/html, application/xhtml+xml;q=0.9, */*;q=0.5";

/// RAII concurrency guard ensuring a key is ALWAYS removed from a lock set on normal exit,
/// early error return, future cancellation, or panic.
pub(crate) struct SetLockGuard {
    set: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl SetLockGuard {
    pub(crate) fn try_acquire(set: Arc<Mutex<HashSet<String>>>, key: String) -> Option<Self> {
        let inserted = {
            let mut guard = set.lock().ok()?;
            guard.insert(key.clone())
        };
        if inserted {
            Some(Self { set, key })
        } else {
            None
        }
    }
}

impl Drop for SetLockGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.key);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshTrigger {
    Manual,
    Scheduled,
}

#[derive(Debug)]
enum AutoFullTextError {
    /// Network failure, non-2xx HTTP response, or HTML decode/extract failure -> safe to fall back to RSS summary.
    Fallbackable(String),
    /// Any SQLite read/write/commit failure -> MUST propagate to `db_error` and abort ETag/success commit.
    Database(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlScanStats {
    pub max_depth: usize,
    pub total_events: usize,
    pub item_count: usize,
}

#[derive(Debug, Clone)]
pub struct ConvertedMarkdown {
    pub markdown: String,
    pub image_urls: Vec<String>,
    pub(crate) slots: ImageSlots,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImageSlot {
    pub slot_id: usize,
    pub alt: String,
    pub url: String,
    pub inline: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ImageSlots {
    pub prefix: String,
    pub entries: Vec<ImageSlot>,
}

impl ImageSlots {
    pub(crate) fn fresh() -> Self {
        Self {
            prefix: format!("KUU{}X", Uuid::new_v4().simple()),
            entries: Vec::new(),
        }
    }

    fn insert(&mut self, alt: &str, url: String) -> String {
        let slot_id = self.entries.len();
        self.entries.push(ImageSlot {
            slot_id,
            alt: alt.to_owned(),
            inline: is_kuu_inline_url(&url),
            url,
        });
        format!("{}{slot_id}Z", self.prefix)
    }

    // Wrappers and cells can consume the last few bytes of their child
    // budget. A marker is prefix + at most five decimal digits + Z.
    fn bounded<'a>(&self, text: &'a str, cap: usize) -> &'a str {
        if self.prefix.is_empty() {
            return slice_markdown_prefix(text, cap);
        }
        let cut = slice_utf8_prefix(text, cap);
        if text.len() == cut.len() {
            return cut;
        }
        let start = cut.len().saturating_sub(self.prefix.len() + 6);
        for (i, _) in text.as_bytes()[start..cut.len()]
            .iter()
            .enumerate()
            .filter(|(_, b)| **b == b'K')
        {
            let i = start + i;
            if let Some(rest) = text[i..].strip_prefix(&self.prefix) {
                let digits = rest.bytes().take(5).take_while(u8::is_ascii_digit).count();
                if i + self.prefix.len() + digits + 1 > cut.len() {
                    return &text[..i];
                }
            }
        }
        cut
    }
}

#[derive(Debug, Clone)]
struct ParsedFeedBundle {
    title: String,
    description: String,
    site_url: Option<String>,
    entries: Vec<ParsedEntryItem>,
}

#[derive(Debug, Clone)]
struct ParsedEntryItem {
    guid: String,
    original_url: String,
    canonical_url: String,
    title: String,
    author: Option<String>,
    site_name: Option<String>,
    published_at: Option<String>,
    clipped_at: i64,
    excerpt: String,
    content_markdown: String,
    content_html: String,
    image_urls: Vec<String>,
    has_content_body: bool,
}

#[derive(Debug, Clone)]
pub struct OpmlFeedOutline {
    pub url: String,
    pub url_exceeded_limit: bool,
    pub title: String,
    pub site_url: Option<String>,
    pub description: String,
    pub folder: String,
}

#[derive(Clone)]
pub struct RssService {
    db: Database,
    media_queue: MediaCacheQueue,
    app_handle: Option<AppHandle>,
    refreshing_feeds: Arc<Mutex<HashSet<String>>>,
    upgrading_articles: Arc<Mutex<HashSet<String>>>,
    attempted_auto_fulltext: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    refresh_sem: Arc<Semaphore>,
    parse_sem: Arc<Semaphore>,
    fulltext_backend: FullTextBackend,
    #[cfg(test)]
    allow_loopback_http: bool,
}

impl RssService {
    pub fn new(
        db: Database,
        media_queue: MediaCacheQueue,
        app_handle: Option<AppHandle>,
    ) -> Self {
        let fulltext_backend = FullTextBackend::defuddle_with_fallback(app_handle.clone());
        Self {
            db,
            media_queue,
            app_handle,
            refreshing_feeds: Arc::new(Mutex::new(HashSet::new())),
            upgrading_articles: Arc::new(Mutex::new(HashSet::new())),
            attempted_auto_fulltext: Arc::new(Mutex::new(HashMap::new())),
            refresh_sem: Arc::new(Semaphore::new(GLOBAL_REFRESH_CONCURRENCY)),
            parse_sem: Arc::new(Semaphore::new(GLOBAL_PARSE_CONCURRENCY)),
            fulltext_backend,
            #[cfg(test)]
            allow_loopback_http: false,
        }
    }

    pub fn request_shutdown(&self) {
        self.fulltext_backend.request_shutdown();
    }

    pub fn shutdown_blocking(&self) {
        self.fulltext_backend.shutdown_blocking();
    }

    #[cfg(test)]
    pub(crate) fn new_allow_loopback_for_test(
        db: Database,
        media_queue: MediaCacheQueue,
        app_handle: Option<AppHandle>,
    ) -> Self {
        Self::new_with_backend_for_test(db, media_queue, app_handle, FullTextBackend::rust_only())
    }

    #[cfg(test)]
    pub(crate) fn new_with_backend_for_test(
        db: Database,
        media_queue: MediaCacheQueue,
        app_handle: Option<AppHandle>,
        fulltext_backend: FullTextBackend,
    ) -> Self {
        Self {
            db,
            media_queue,
            app_handle,
            refreshing_feeds: Arc::new(Mutex::new(HashSet::new())),
            upgrading_articles: Arc::new(Mutex::new(HashSet::new())),
            attempted_auto_fulltext: Arc::new(Mutex::new(HashMap::new())),
            refresh_sem: Arc::new(Semaphore::new(GLOBAL_REFRESH_CONCURRENCY)),
            parse_sem: Arc::new(Semaphore::new(GLOBAL_PARSE_CONCURRENCY)),
            fulltext_backend,
            allow_loopback_http: true,
        }
    }

    pub fn clear_attempted_auto_fulltext(&self, feed_id: &str) {
        if let Ok(mut map) = self.attempted_auto_fulltext.lock() {
            map.remove(feed_id);
        }
    }

    fn is_auto_fulltext_attempted(&self, feed_id: &str, article_id: &str, generation: i64) -> bool {
        self.attempted_auto_fulltext
            .lock()
            .ok()
            .and_then(|map| {
                map.get(feed_id)
                    .map(|set| set.contains(&format!("{generation}:{article_id}")))
            })
            .unwrap_or(false)
    }

    fn mark_auto_fulltext_attempted(&self, feed_id: &str, article_id: &str, generation: i64) {
        if let Ok(mut map) = self.attempted_auto_fulltext.lock() {
            let set = map.entry(feed_id.to_string()).or_default();
            if set.len() >= 2000 {
                set.clear();
            }
            set.insert(format!("{generation}:{article_id}"));
        }
    }

    fn unmark_auto_fulltext_attempted(&self, feed_id: &str, article_id: &str, generation: i64) {
        if let Ok(mut map) = self.attempted_auto_fulltext.lock() {
            if let Some(set) = map.get_mut(feed_id) {
                set.remove(&format!("{generation}:{article_id}"));
            }
        }
    }

    async fn fetch_http(&self, url: &str, opts: SafeHttpOptions) -> Result<SafeHttpResponse, String> {
        #[cfg(test)]
        if self.allow_loopback_http {
            return crate::media::fetch_http_bytes_allow_loopback_for_test(url, opts).await;
        }
        fetch_http_bytes_ssrf_safe(url, opts).await
    }

    fn validate_url_for_service(&self, raw: &str) -> Result<String, String> {
        #[cfg(test)]
        if self.allow_loopback_http {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
                return Err("Invalid test URL length".to_string());
            }
            let parsed = Url::parse(trimmed).map_err(|e| format!("Invalid URL: {e}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err("Disallowed URL scheme".to_string());
            }
            return Ok(trimmed.to_string());
        }
        validate_feed_url(raw)
    }

    fn canonicalize_url_for_service(&self, raw: &str) -> Result<String, String> {
        #[cfg(test)]
        if self.allow_loopback_http {
            let trimmed = self.validate_url_for_service(raw)?;
            let mut parsed = Url::parse(&trimmed).map_err(|e| format!("Invalid URL: {e}"))?;
            parsed.set_fragment(None);
            return Ok(parsed.to_string());
        }
        canonicalize_feed_url(raw)
    }

    /// Starts the background RSS polling scheduler: waits 15s after app launch, then scans
    /// due feeds every 60s using the unified `refresh_feed_internal` pipeline.
    pub fn spawn_scheduler(&self) {
        let service = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                service.run_due_scheduled_refreshes().await;
            }
        });
    }

    async fn run_due_scheduled_refreshes(&self) {
        let records = match self.db.list_feed_records().await {
            Ok(list) => list,
            Err(err) => {
                eprintln!("[kuu] Scheduler failed listing feeds: {err}");
                return;
            }
        };
        let now_ms = Utc::now().timestamp_millis();
        let due_ids: Vec<String> = records
            .into_iter()
            .filter(|rec| is_feed_due(rec, now_ms))
            .map(|rec| rec.item.id)
            .collect();

        let mut handles = Vec::with_capacity(due_ids.len());
        for feed_id in due_ids {
            let svc = self.clone();
            handles.push(tokio::spawn(async move {
                let _ = svc
                    .refresh_feed_internal(feed_id, RefreshTrigger::Scheduled)
                    .await;
            }));
        }
        for handle in handles {
            let _ = handle.await;
        }

        // P1-2 / P1-3: Cross-round background media backfill from persisted `article_pending_media`
        // strictly limited to enabled feeds (`f.enabled = 1`), with exponential backoff and
        // global `in_flight` deduplication.
        let mut budget = MAX_IMAGES_PER_FEED_REFRESH;
        let mut incomplete = false;
        if let Err(e) = self
            .backfill_pending_rss_media(None, true, &mut budget, &mut incomplete)
            .await
        {
            eprintln!("[kuu] Media backfill: {e}");
        }
    }

    /// Backfills due, uncached RSS images strictly from persisted `article_pending_media` rows
    /// produced at ingestion. Never reinterpret stored or user-edited Markdown on backfill.
    pub async fn backfill_pending_rss_media(
        &self,
        feed_id: Option<String>,
        require_enabled_feed: bool,
        remaining_budget: &mut usize,
        media_incomplete: &mut bool,
    ) -> Result<usize, String> {
        if *remaining_budget == 0 {
            return Ok(0);
        }
        // P1-1: Never eagerly grab summary images for articles currently undergoing full-text upgrade.
        let upgrading_snapshot: HashSet<String> = self
            .upgrading_articles
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        let job_kind = match (&feed_id, require_enabled_feed) {
            (Some(fid), false) => MediaJobKind::ManualFeed {
                feed_id: fid.clone(),
            },
            _ => MediaJobKind::AutoRss {
                feed_id: feed_id.clone(),
            },
        };

        let now_ms = Utc::now().timestamp_millis();
        let pending_rows = self
            .db
            .list_pending_media_for_backfill(feed_id, require_enabled_feed, now_ms, 400)
            .await?;

        // Preserve DB ordering (`next_retry_at ASC, created_at ASC`) while grouping per (article_id, rev)
        let mut groups: Vec<(String, i64, i64, Vec<String>)> = Vec::new();
        let mut group_idx: HashMap<(String, i64, i64), usize> = HashMap::new();
        for row in pending_rows {
            if upgrading_snapshot.contains(&format!("{}:{}", row.trash_generation, row.article_id))
            {
                continue;
            }
            let key = (
                row.article_id.clone(),
                row.content_revision,
                row.trash_generation,
            );
            if let Some(&idx) = group_idx.get(&key) {
                groups[idx].3.push(row.original_url);
            } else {
                let idx = groups.len();
                group_idx.insert(key, idx);
                groups.push((
                    row.article_id,
                    row.content_revision,
                    row.trash_generation,
                    vec![row.original_url],
                ));
            }
        }

        let mut queued_total = 0usize;
        for (article_id, rev, generation, urls) in groups {
            let outcome = self.media_queue.enqueue_rss_budgeted(
                ImageJob {
                    expected_trash_generation: generation,
                    article_id,
                    expected_content_revision: rev,
                    urls,
                    kind: job_kind.clone(),
                },
                *remaining_budget,
            );
            match outcome.result {
                EnqueueResult::Enqueued => {
                    *remaining_budget = remaining_budget.saturating_sub(outcome.enqueued_count);
                    queued_total += outcome.enqueued_count;
                    if outcome.has_more_not_in_flight {
                        *media_incomplete = true;
                    }
                }
                EnqueueResult::AlreadyInFlight => {
                    // Already actively downloading/queued in MediaCacheQueue: zero budget consumed.
                }
                EnqueueResult::BudgetExhausted
                | EnqueueResult::QueueFull
                | EnqueueResult::Closed => {
                    *media_incomplete = true;
                    break;
                }
            }
        }
        Ok(queued_total)
    }

    async fn run_cpu_bounded<T, F>(&self, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, String> + Send + 'static,
    {
        let _permit = self
            .parse_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "RSS parse worker semaphore closed".to_string())?;
        tokio::task::spawn_blocking(f)
            .await
            .map_err(|e| format!("RSS parse worker join error: {e}"))?
    }

    fn emit_feed_refreshed(&self, result: &FeedRefreshResult) {
        if let Some(ref handle) = self.app_handle {
            let _ = handle.emit(
                EVENT_FEED_REFRESHED,
                FeedRefreshedPayload {
                    feed_id: result.feed_id.clone(),
                    added_count: result.added_count,
                    linked_count: result.linked_count,
                    skipped_count: result.skipped_count,
                    not_modified: result.not_modified,
                    error: result.error.clone(),
                },
            );
        }
    }

    fn emit_article_content_updated(
        &self,
        trash_generation: i64,
        article_id: &str,
        content_revision: i64,
    ) {
        if let Some(ref handle) = self.app_handle {
            let _ = handle.emit(
                EVENT_ARTICLE_CONTENT_UPDATED,
                ArticleContentUpdatedPayload {
                    trash_generation,
                    article_id: article_id.to_string(),
                    content_revision,
                },
            );
        }
    }

    pub async fn add_feed(&self, input: AddFeedInput) -> Result<AddFeedResponse, String> {
        let requested_url = self.validate_url_for_service(&input.url)?;
        let requested_canonical = self.canonicalize_url_for_service(&requested_url)?;

        if let Some(existing) = self
            .db
            .find_feed_by_canonical_url(requested_canonical.clone())
            .await?
        {
            return Ok(AddFeedResponse {
                feed: existing,
                already_subscribed: true,
                initial_refresh: None,
            });
        }

        // P1-2: Acquire the global 4-way `refresh_sem` BEFORE the very first HTTP GET,
        // holding this single permit across discovery, candidate validation, DB insert, and
        // initial entry ingestion (never re-acquiring inside helpers to guarantee zero deadlock).
        let _sem_permit = self
            .refresh_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "RSS refresh semaphore closed".to_string())?;

        // First safe HTTP GET on the user-provided URL
        let first_resp = self
            .fetch_http(
                &requested_url,
                SafeHttpOptions {
                    accept: Some(FEED_ACCEPT_HEADER),
                    max_bytes: MAX_HTTP_BODY_BYTES,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                format!(
                    "无法获取订阅地址 ({})：{}",
                    sanitize_url_for_log(&requested_url),
                    sanitize_error_message(&e)
                )
            })?;

        let SafeHttpResponse::Ok {
            final_url,
            content_type,
            etag,
            last_modified,
            bytes,
        } = first_resp
        else {
            return Err("订阅地址返回了异常的 304 响应".to_string());
        };

        // Try direct feed parse first
        let direct_parse = self
            .parse_feed_bytes_bounded(bytes.clone(), final_url.clone(), content_type.clone())
            .await;

        let (
            actual_feed_url,
            actual_canonical,
            actual_final_url,
            parsed_bundle,
            final_etag,
            final_lm,
        ) = match direct_parse {
            Ok(bundle) => (
                requested_url.clone(),
                requested_canonical.clone(),
                final_url,
                bundle,
                etag,
                last_modified,
            ),
            Err(first_err) => {
                if !looks_like_html(content_type.as_deref(), &bytes) {
                    return Err(format!(
                        "该链接不是有效的 RSS / Atom / JSON Feed ({})：{}",
                        sanitize_url_for_log(&requested_url),
                        first_err
                    ));
                }

                // Discover <link rel="alternate" type="application/rss+xml|atom+xml|feed+json">
                let base_for_disc = final_url.clone();
                let ct_for_disc = content_type.clone();
                let candidates = self
                    .run_cpu_bounded(move || {
                        let html_utf8 =
                            decode_html_bytes(&bytes, ct_for_disc.as_deref(), MAX_HTTP_BODY_BYTES)?;
                        discover_feed_links_from_html(&html_utf8, &base_for_disc)
                    })
                    .await?;

                if candidates.is_empty() {
                    return Err(format!(
                        "未在该网页自动发现 RSS / Atom 订阅源 ({})",
                        sanitize_url_for_log(&requested_url)
                    ));
                }

                let mut resolved = None;
                let mut last_disc_err = String::new();
                for candidate_url in candidates.into_iter().take(3) {
                    let cand_canonical = match self.canonicalize_url_for_service(&candidate_url) {
                        Ok(c) => c,
                        Err(e) => {
                            last_disc_err = e;
                            continue;
                        }
                    };

                    if let Some(existing) = self
                        .db
                        .find_feed_by_canonical_url(cand_canonical.clone())
                        .await?
                    {
                        return Ok(AddFeedResponse {
                            feed: existing,
                            already_subscribed: true,
                            initial_refresh: None,
                        });
                    }

                    match self
                        .fetch_http(
                            &candidate_url,
                            SafeHttpOptions {
                                accept: Some(FEED_ACCEPT_HEADER),
                                max_bytes: MAX_HTTP_BODY_BYTES,
                                ..Default::default()
                            },
                        )
                        .await
                    {
                        Ok(SafeHttpResponse::Ok {
                            final_url: disc_final,
                            content_type: disc_ct,
                            etag: disc_etag,
                            last_modified: disc_lm,
                            bytes: disc_bytes,
                        }) => {
                            match self
                                .parse_feed_bytes_bounded(disc_bytes, disc_final.clone(), disc_ct)
                                .await
                            {
                                Ok(bundle) => {
                                    resolved = Some((
                                        candidate_url,
                                        cand_canonical,
                                        disc_final,
                                        bundle,
                                        disc_etag,
                                        disc_lm,
                                    ));
                                    break;
                                }
                                Err(e) => last_disc_err = e,
                            }
                        }
                        Ok(SafeHttpResponse::NotModified { .. }) => {}
                        Err(e) => last_disc_err = sanitize_error_message(&e),
                    }
                }

                match resolved {
                    Some(ok) => ok,
                    None => {
                        return Err(format!(
                            "自动发现的订阅源验证失败 ({})：{}",
                            sanitize_url_for_log(&requested_url),
                            last_disc_err
                        ));
                    }
                }
            }
        };

        let fallback_title = Url::parse(&actual_feed_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| truncate_chars(h, MAX_FEED_TITLE_CHARS)))
            .unwrap_or_else(|| "未命名订阅源".to_string());
        let feed_title = if parsed_bundle.title.trim().is_empty() {
            fallback_title
        } else {
            truncate_chars(&parsed_bundle.title, MAX_FEED_TITLE_CHARS)
        };

        // P1-2: Pre-allocate feed_id and acquire per-feed RAII lock BEFORE inserting into DB
        // (while already holding the unified `refresh_sem` permit acquired before HTTP fetch)
        // so the background scheduler or concurrent refresh_feed can NEVER race initial ingest.
        let preallocated_feed_id = Uuid::new_v4().to_string();
        let Some(_feed_guard) =
            SetLockGuard::try_acquire(self.refreshing_feeds.clone(), preallocated_feed_id.clone())
        else {
            return Err("无法获取订阅源初始化并发锁，请重试".to_string());
        };

        let resolved_fetch_full_text = input
            .fetch_full_text
            .unwrap_or_else(|| looks_like_summary_only_feed(&parsed_bundle.entries));

        let (feed_item, already_subscribed) = self
            .db
            .create_feed(NewFeedRecord {
                id: Some(preallocated_feed_id),
                url: actual_feed_url,
                canonical_feed_url: actual_canonical,
                site_url: parsed_bundle.site_url.clone(),
                title: feed_title,
                description: parsed_bundle.description.clone(),
                folder: truncate_chars(
                    input.folder.as_deref().unwrap_or(""),
                    MAX_OPML_FOLDER_CHARS,
                ),
                fetch_interval_min: input.fetch_interval_min.unwrap_or(30),
                fetch_full_text: resolved_fetch_full_text,
            })
            .await?;

        if already_subscribed {
            return Ok(AddFeedResponse {
                feed: feed_item,
                already_subscribed: true,
                initial_refresh: None,
            });
        }

        // Ingest already-fetched initial entries while holding BOTH `_feed_guard` and `_sem_permit`.
        let initial_refresh = self
            .ingest_parsed_feed_entries(
                &feed_item,
                parsed_bundle,
                final_etag,
                final_lm,
                Some(actual_final_url),
                false,
            )
            .await;
        self.emit_feed_refreshed(&initial_refresh);

        let refreshed_feed = self
            .db
            .get_feed_record(feed_item.id.clone())
            .await?
            .map(|r| r.item)
            .unwrap_or(feed_item);

        Ok(AddFeedResponse {
            feed: refreshed_feed,
            already_subscribed: false,
            initial_refresh: Some(initial_refresh),
        })
    }

    pub async fn refresh_feed(&self, id: String) -> Result<FeedRefreshResult, String> {
        self.refresh_feed_internal(id, RefreshTrigger::Manual).await
    }

    pub async fn refresh_all_feeds(&self) -> Result<Vec<FeedRefreshResult>, String> {
        let records = self.db.list_feed_records().await?;
        let enabled_feeds: Vec<(String, String)> = records
            .into_iter()
            .filter(|r| r.item.enabled)
            .map(|r| (r.item.id, r.item.title))
            .collect();

        let mut handles = Vec::with_capacity(enabled_feeds.len());
        for (feed_id, feed_title) in enabled_feeds {
            let svc = self.clone();
            handles.push((
                feed_id.clone(),
                feed_title,
                tokio::spawn(async move {
                    svc.refresh_feed_internal(feed_id, RefreshTrigger::Manual)
                        .await
                }),
            ));
        }

        let mut results = Vec::with_capacity(handles.len());
        for (feed_id, feed_title, handle) in handles {
            match handle.await {
                Ok(Ok(res)) => results.push(res),
                Ok(Err(err)) => {
                    let safe_err = sanitize_error_message(&err);
                    eprintln!("[kuu] refresh_all_feeds worker error ({feed_id}): {safe_err}");
                    let failed = FeedRefreshResult {
                        feed_id,
                        feed_title,
                        added_count: 0,
                        linked_count: 0,
                        skipped_count: 0,
                        not_modified: false,
                        media_queued_count: 0,
                        error: Some(safe_err),
                    };
                    self.emit_feed_refreshed(&failed);
                    results.push(failed);
                }
                Err(err) => {
                    let safe_err =
                        sanitize_error_message(&format!("刷新任务异常中断: {err}"));
                    eprintln!("[kuu] refresh_all_feeds task join error ({feed_id}): {safe_err}");
                    let failed = FeedRefreshResult {
                        feed_id,
                        feed_title,
                        added_count: 0,
                        linked_count: 0,
                        skipped_count: 0,
                        not_modified: false,
                        media_queued_count: 0,
                        error: Some(safe_err),
                    };
                    self.emit_feed_refreshed(&failed);
                    results.push(failed);
                }
            }
        }
        Ok(results)
    }

    async fn refresh_feed_internal(
        &self,
        feed_id: String,
        trigger: RefreshTrigger,
    ) -> Result<FeedRefreshResult, String> {
        let Some(feed_rec) = self.db.get_feed_record(feed_id.clone()).await? else {
            return Err(format!("Feed not found: {feed_id}"));
        };

        if trigger == RefreshTrigger::Scheduled && !feed_rec.item.enabled {
            return Ok(FeedRefreshResult {
                feed_id: feed_rec.item.id,
                feed_title: feed_rec.item.title,
                added_count: 0,
                linked_count: 0,
                skipped_count: 0,
                not_modified: false,
                media_queued_count: 0,
                error: None,
            });
        }

        // Acquire per-feed RAII lock BEFORE waiting on global 4-way refresh semaphore.
        let Some(_feed_guard) =
            SetLockGuard::try_acquire(self.refreshing_feeds.clone(), feed_id.clone())
        else {
            return Ok(FeedRefreshResult {
                feed_id: feed_rec.item.id,
                feed_title: feed_rec.item.title,
                added_count: 0,
                linked_count: 0,
                skipped_count: 0,
                not_modified: false,
                media_queued_count: 0,
                error: if trigger == RefreshTrigger::Manual {
                    Some("该订阅源正在刷新中".to_string())
                } else {
                    None
                },
            });
        };

        let _sem_permit = self
            .refresh_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "RSS refresh semaphore closed".to_string())?;

        // Re-check feed state after waiting in queue
        let Some(latest_rec) = self.db.get_feed_record(feed_id.clone()).await? else {
            return Ok(FeedRefreshResult {
                feed_id,
                feed_title: feed_rec.item.title,
                added_count: 0,
                linked_count: 0,
                skipped_count: 0,
                not_modified: false,
                media_queued_count: 0,
                error: None,
            });
        };
        if (trigger == RefreshTrigger::Scheduled || feed_rec.item.enabled)
            && !latest_rec.item.enabled
        {
            return Ok(FeedRefreshResult {
                feed_id: latest_rec.item.id,
                feed_title: latest_rec.item.title,
                added_count: 0,
                linked_count: 0,
                skipped_count: 0,
                not_modified: false,
                media_queued_count: 0,
                error: None,
            });
        }

        let require_enabled = trigger == RefreshTrigger::Scheduled || latest_rec.item.enabled;
        // P1-8: Bind conditional validators strictly to stored `etag_source_url`.
        // If `etag_source_url` is absent, skip sending stale unbound validators so this fetch
        // establishes a fresh URL-bound validator.
        let (if_none_match, if_modified_since, conditional_target_url) =
            if latest_rec.etag_source_url.is_some() {
                (
                    latest_rec.etag.clone(),
                    latest_rec.last_modified.clone(),
                    latest_rec.etag_source_url.clone(),
                )
            } else {
                (None, None, None)
            };

        let now = Utc::now().timestamp_millis();
        let fetch_res = self
            .fetch_http(
                &latest_rec.item.url,
                SafeHttpOptions {
                    accept: Some(FEED_ACCEPT_HEADER),
                    if_none_match,
                    if_modified_since,
                    conditional_target_url,
                    max_bytes: MAX_HTTP_BODY_BYTES,
                    ..Default::default()
                },
            )
            .await;

        let result = match fetch_res {
            Ok(SafeHttpResponse::NotModified {
                etag,
                last_modified,
            }) => {
                // Verify feed still exists, run full-text backfill BEFORE committing 304 success
                // so any DB failure records a refresh error instead of false-positive success.
                let mut commit_error: Option<String> = None;
                let mut budget = MAX_IMAGES_PER_FEED_REFRESH;
                let mut incomplete = false;
                let mut queued_total = 0usize;
                match self.db.get_feed_record(latest_rec.item.id.clone()).await {
                    Ok(Some(check)) => {
                        if !require_enabled || check.item.enabled {
                            if check.item.fetch_full_text && check.item.enabled {
                                let job_kind = if trigger == RefreshTrigger::Scheduled {
                                    MediaJobKind::AutoRss {
                                        feed_id: Some(check.item.id.clone()),
                                    }
                                } else {
                                    MediaJobKind::ManualFeed {
                                        feed_id: check.item.id.clone(),
                                    }
                                };
                                match self
                                    .backfill_existing_feed_fulltext(
                                        &check.item,
                                        AUTO_FULLTEXT_MAX_PER_REFRESH,
                                        &job_kind,
                                        &mut budget,
                                        &mut incomplete,
                                    )
                                    .await
                                {
                                    Ok(q) => queued_total += q,
                                    Err(err) => {
                                        let safe_err = sanitize_error_message(&err);
                                        let _ = self
                                            .db
                                            .record_feed_refresh_error(
                                                latest_rec.item.id.clone(),
                                                now,
                                                safe_err.clone(),
                                            )
                                            .await;
                                        commit_error = Some(safe_err);
                                    }
                                }
                            }
                            if commit_error.is_none() {
                                match self
                                    .backfill_pending_rss_media(
                                        Some(latest_rec.item.id.clone()),
                                        require_enabled,
                                        &mut budget,
                                        &mut incomplete,
                                    )
                                    .await
                                {
                                    Ok(n) => queued_total += n,
                                    Err(err) => {
                                        let msg = sanitize_error_message(&err);
                                        let _ = self
                                            .db
                                            .record_feed_refresh_error(
                                                latest_rec.item.id.clone(),
                                                now,
                                                msg.clone(),
                                            )
                                            .await;
                                        commit_error = Some(msg)
                                    }
                                }
                            }
                            if commit_error.is_none() {
                                if let Err(err) = self
                                    .db
                                    .record_feed_refresh_success(
                                        latest_rec.item.id.clone(),
                                        now,
                                        etag,
                                        last_modified,
                                        latest_rec.etag_source_url.clone(),
                                        None,
                                        None,
                                        true,
                                        require_enabled,
                                    )
                                    .await
                                {
                                    commit_error = Some(sanitize_error_message(&err));
                                }
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        commit_error = Some(sanitize_error_message(&err));
                    }
                }
                FeedRefreshResult {
                    feed_id: latest_rec.item.id,
                    feed_title: latest_rec.item.title,
                    added_count: 0,
                    linked_count: 0,
                    skipped_count: 0,
                    not_modified: true,
                    media_queued_count: queued_total,
                    error: commit_error,
                }
            }
            Ok(SafeHttpResponse::Ok {
                final_url,
                content_type,
                etag,
                last_modified,
                bytes,
            }) => match self
                .parse_feed_bytes_bounded(bytes, final_url.clone(), content_type)
                .await
            {
                Ok(bundle) => {
                    self.ingest_parsed_feed_entries(
                        &latest_rec.item,
                        bundle,
                        etag,
                        last_modified,
                        Some(final_url),
                        require_enabled,
                    )
                    .await
                }
                Err(parse_err) => {
                    let safe_err = sanitize_error_message(&parse_err);
                    eprintln!(
                        "[kuu] RSS parse failed for {} ({}): {}",
                        latest_rec.item.id,
                        sanitize_url_for_log(&latest_rec.item.url),
                        safe_err
                    );
                    let _ = self
                        .db
                        .record_feed_refresh_error(
                            latest_rec.item.id.clone(),
                            now,
                            safe_err.clone(),
                        )
                        .await;
                    FeedRefreshResult {
                        feed_id: latest_rec.item.id,
                        feed_title: latest_rec.item.title,
                        added_count: 0,
                        linked_count: 0,
                        skipped_count: 0,
                        not_modified: false,
                        media_queued_count: 0,
                        error: Some(safe_err),
                    }
                }
            },
            Err(fetch_err) => {
                let safe_err = sanitize_error_message(&fetch_err);
                eprintln!(
                    "[kuu] RSS fetch failed for {} ({}): {}",
                    latest_rec.item.id,
                    sanitize_url_for_log(&latest_rec.item.url),
                    safe_err
                );
                let _ = self
                    .db
                    .record_feed_refresh_error(latest_rec.item.id.clone(), now, safe_err.clone())
                    .await;
                FeedRefreshResult {
                    feed_id: latest_rec.item.id,
                    feed_title: latest_rec.item.title,
                    added_count: 0,
                    linked_count: 0,
                    skipped_count: 0,
                    not_modified: false,
                    media_queued_count: 0,
                    error: Some(safe_err),
                }
            }
        };

        self.emit_feed_refreshed(&result);
        Ok(result)
    }

    async fn ingest_parsed_feed_entries(
        &self,
        feed: &FeedItem,
        bundle: ParsedFeedBundle,
        etag: Option<String>,
        last_modified: Option<String>,
        etag_source_url: Option<String>,
        require_feed_enabled: bool,
    ) -> FeedRefreshResult {
        let now = Utc::now().timestamp_millis();
        let mut added_count = 0usize;
        let mut linked_count = 0usize;
        let mut skipped_count = 0usize;
        let mut media_queued_count = 0usize;
        let mut db_error: Option<String> = None;
        let mut feed_aborted = false;
        let mut media_incomplete = false;
        let mut auto_fulltext_used = 0usize;
        let mut queued_images_budget = MAX_IMAGES_PER_FEED_REFRESH;

        let feed_site_name = truncate_chars(&feed.title, MAX_FEED_TITLE_CHARS);
        let entry_job_kind = if require_feed_enabled {
            MediaJobKind::AutoRss {
                feed_id: Some(feed.id.clone()),
            }
        } else {
            MediaJobKind::ManualFeed {
                feed_id: feed.id.clone(),
            }
        };

        for entry in bundle.entries.into_iter().take(MAX_ENTRIES_PER_REFRESH) {
            let summary_image_urls = entry.image_urls;
            let entry_referrer_url = entry.original_url.clone();
            let will_try_auto_fulltext =
                feed.fetch_full_text && feed.enabled && auto_fulltext_used < AUTO_FULLTEXT_MAX_PER_REFRESH;
            let initial_pending_retry_at = if will_try_auto_fulltext {
                Utc::now().timestamp_millis().saturating_add(90_000)
            } else {
                0
            };
            let ingest_item = RssIngestArticle {
                feed_id: feed.id.clone(),
                guid: entry.guid,
                original_url: entry.original_url,
                canonical_url: entry.canonical_url,
                title: entry.title,
                author: entry.author,
                site_name: entry.site_name.or_else(|| Some(feed_site_name.clone())),
                published_at: entry.published_at,
                excerpt: entry.excerpt,
                content_markdown: entry.content_markdown,
                content_html: entry.content_html,
                clipped_at: entry.clipped_at,
                pending_image_urls: summary_image_urls.clone(),
                referrer_url: Some(entry_referrer_url),
                initial_pending_retry_at,
            };

            match self
                .db
                .upsert_rss_item(ingest_item, require_feed_enabled)
                .await
            {
                Ok(RssUpsertOutcome::Inserted {
                    article_id,
                    content_revision,
                }) => {
                    added_count += 1;
                    let generation = 0; // new row, guaranteed by the INSERT

                    // P1-1 / P1-3: Revision-1 pending candidates were already persisted atomically
                    // inside `upsert_rss_item` (held back 30s when auto full-text runs so background
                    // backfill cannot preempt it). Determine final revision BEFORE spending budget.
                    let (final_rev, final_image_urls) = if will_try_auto_fulltext {
                        auto_fulltext_used += 1;
                        match self
                            .fetch_article_full_text_auto_resolve(
                                generation,
                                feed.id.clone(),
                                article_id.clone(),
                                content_revision,
                            )
                            .await
                        {
                            Ok(Some((upgraded_rev, upgraded_imgs))) => {
                                // `upgrade_full_text_with_candidates` already cleared rev-1
                                // and persisted rev-2 pending rows (`next_retry_at = 0`) atomically.
                                (upgraded_rev, upgraded_imgs)
                            }
                            Err(AutoFullTextError::Database(err)) => {
                                // P1-1: Database error during auto full-text MUST abort commit of
                                // ETag / last_success_at while keeping rev-1 summary & candidates intact.
                                self.unmark_auto_fulltext_attempted(
                                    &feed.id,
                                    &article_id,
                                    generation,
                                );
                                db_error = Some(err);
                                break;
                            }
                            res @ (Ok(None) | Err(AutoFullTextError::Fallbackable(_))) => {
                                // P2-3: Record attempted so backfill in the same refresh never retries the same failed/unchanged URL.
                                self.mark_auto_fulltext_attempted(
                                    &feed.id,
                                    &article_id,
                                    generation,
                                );
                                if let Err(AutoFullTextError::Fallbackable(reason)) = res {
                                    eprintln!(
                                        "[kuu] Auto full-text fallback for {} ({}): {}",
                                        article_id,
                                        sanitize_url_for_log(&feed.url),
                                        sanitize_error_message(&reason)
                                    );
                                }
                                // P1-3: Re-verify feed still exists, link still exists, and (if
                                // scheduled or feed started enabled) feed has NOT been paused before
                                // releasing rev-1 summary holdback or enqueueing summary images!
                                let require_enabled_now = require_feed_enabled || feed.enabled;
                                match self
                                    .db
                                    .check_feed_article_active(
                                        feed.id.clone(),
                                        article_id.clone(),
                                        require_enabled_now,
                                        generation,
                                        content_revision,
                                        !summary_image_urls.is_empty(),
                                    )
                                    .await
                                {
                                    Ok(crate::db::Eligibility::Eligible) => {}
                                    Ok(
                                        crate::db::Eligibility::ArticleUnavailable
                                        | crate::db::Eligibility::StaleGeneration,
                                    ) => continue,
                                    Ok(crate::db::Eligibility::FeedUnavailable) => {
                                        feed_aborted = true;
                                        break;
                                    }
                                    Err(err) => {
                                        db_error = Some(err);
                                        break;
                                    }
                                }
                                (content_revision, summary_image_urls)
                            }
                        }
                    } else {
                        if require_feed_enabled {
                            match self
                                .db
                                .check_feed_article_active(
                                    feed.id.clone(),
                                    article_id.clone(),
                                    true,
                                    generation,
                                    content_revision,
                                    false,
                                )
                                .await
                            {
                                Ok(crate::db::Eligibility::Eligible) => {}
                                Ok(
                                    crate::db::Eligibility::ArticleUnavailable
                                    | crate::db::Eligibility::StaleGeneration,
                                ) => continue,
                                Ok(crate::db::Eligibility::FeedUnavailable) => {
                                    feed_aborted = true;
                                    break;
                                }
                                Err(err) => {
                                    db_error = Some(err);
                                    break;
                                }
                            }
                        }
                        (content_revision, summary_image_urls)
                    };

                    if !final_image_urls.is_empty() {
                        let outcome = self.media_queue.enqueue_rss_budgeted(
                            ImageJob {
                                expected_trash_generation: generation,
                                article_id,
                                expected_content_revision: final_rev,
                                urls: final_image_urls,
                                kind: entry_job_kind.clone(),
                            },
                            queued_images_budget,
                        );
                        match outcome.result {
                            EnqueueResult::Enqueued => {
                                queued_images_budget =
                                    queued_images_budget.saturating_sub(outcome.enqueued_count);
                                media_queued_count += outcome.enqueued_count;
                                if outcome.has_more_not_in_flight {
                                    media_incomplete = true;
                                }
                            }
                            EnqueueResult::AlreadyInFlight => {}
                            EnqueueResult::BudgetExhausted
                            | EnqueueResult::QueueFull
                            | EnqueueResult::Closed => {
                                media_incomplete = true;
                            }
                        }
                    }
                }
                Ok(RssUpsertOutcome::LinkedExisting { .. }) => {
                    linked_count += 1;
                }
                Ok(RssUpsertOutcome::Duplicate { .. })
                | Ok(RssUpsertOutcome::SkippedTrashed | RssUpsertOutcome::SkippedConflict) => {
                    skipped_count += 1;
                }
                Ok(RssUpsertOutcome::SkippedFeedDeleted) => {
                    feed_aborted = true;
                    break;
                }
                Err(err) => {
                    db_error = Some(err);
                    break;
                }
            }
        }

        // Backfill existing rev-1 summary articles when `fetch_full_text` is enabled on this feed
        // (e.g. feed was previously imported with summaries only, then user enabled auto full-text).
        if db_error.is_none()
            && !feed_aborted
            && feed.fetch_full_text
            && feed.enabled
            && auto_fulltext_used < AUTO_FULLTEXT_MAX_PER_REFRESH
        {
            match self
                .backfill_existing_feed_fulltext(
                    feed,
                    AUTO_FULLTEXT_MAX_PER_REFRESH - auto_fulltext_used,
                    &entry_job_kind,
                    &mut queued_images_budget,
                    &mut media_incomplete,
                )
                .await
            {
                Ok(queued) => {
                    media_queued_count += queued;
                }
                Err(err) => {
                    db_error = Some(err);
                }
            }
        }

        // P1-2 / P1-3: Backfill due uncached images from persisted `article_pending_media`
        // (global `media_queue.in_flight` automatically deduplicates items queued above).
        if db_error.is_none() && !feed_aborted && queued_images_budget > 0 {
            let backfilled = self
                .backfill_pending_rss_media(
                    Some(feed.id.clone()),
                    require_feed_enabled,
                    &mut queued_images_budget,
                    &mut media_incomplete,
                )
                .await;
            match backfilled {
                Ok(n) => media_queued_count += n,
                Err(e) => db_error = Some(e),
            }
        }

        // CRITICAL: Commit etag / last_modified / etag_source_url / last_success_at ONLY when:
        // 1) ALL entries persisted without DB errors;
        // 2) feed still exists (and stays enabled under scheduled refresh);
        // 3) media queue/budget was NOT incomplete (`!media_incomplete`).
        if let Some(err) = db_error {
            let safe_err = sanitize_error_message(&err);
            let _ = self
                .db
                .record_feed_refresh_error(feed.id.clone(), now, safe_err.clone())
                .await;
            return FeedRefreshResult {
                feed_id: feed.id.clone(),
                feed_title: feed.title.clone(),
                added_count,
                linked_count,
                skipped_count,
                not_modified: false,
                media_queued_count,
                error: Some(safe_err),
            };
        }

        let mut commit_error: Option<String> = None;
        if !feed_aborted {
            match self.db.get_feed_record(feed.id.clone()).await {
                Ok(Some(check)) => {
                    if !require_feed_enabled || check.item.enabled {
                        let (commit_etag, commit_lm, commit_source) = if media_incomplete {
                            (None, None, None)
                        } else {
                            (etag, last_modified, etag_source_url)
                        };
                        if let Err(err) = self
                            .db
                            .record_feed_refresh_success(
                                feed.id.clone(),
                                now,
                                commit_etag,
                                commit_lm,
                                commit_source,
                                bundle.site_url,
                                if bundle.description.is_empty() {
                                    None
                                } else {
                                    Some(bundle.description)
                                },
                                false,
                                require_feed_enabled || feed.enabled,
                            )
                            .await
                        {
                            commit_error = Some(sanitize_error_message(&err));
                        }
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    commit_error = Some(sanitize_error_message(&err));
                }
            }
        }

        FeedRefreshResult {
            feed_id: feed.id.clone(),
            feed_title: feed.title.clone(),
            added_count,
            linked_count,
            skipped_count,
            not_modified: false,
            media_queued_count,
            error: commit_error,
        }
    }

    /// Upgrades existing rev-1 summary articles in a feed when `fetch_full_text` is enabled.
    /// Paginates via keyset cursor so older articles are never starved behind 40 previously attempted
    /// rev-1 items; rolls back attempt mark on DB errors so transient SQLite errors can be retried.
    async fn backfill_existing_feed_fulltext(
        &self,
        feed: &FeedItem,
        remaining_slots: usize,
        job_kind: &MediaJobKind,
        queued_images_budget: &mut usize,
        media_incomplete: &mut bool,
    ) -> Result<usize, String> {
        if remaining_slots == 0 || !feed.fetch_full_text || !feed.enabled {
            return Ok(0);
        }

        const PAGE_SIZE: usize = 40;
        const MAX_SCAN_PAGES: usize = 25;
        let mut cursor: Option<(i64, String)> = None;
        let mut used = 0usize;
        let mut media_queued = 0usize;

        for _page in 0..MAX_SCAN_PAGES {
            if used >= remaining_slots {
                break;
            }
            let candidates = self
                .db
                .list_feed_articles_needing_fulltext(feed.id.clone(), cursor.clone(), PAGE_SIZE)
                .await?;
            if candidates.is_empty() {
                break;
            }
            let exhausted = candidates.len() < PAGE_SIZE;
            if let Some((last_id, _, last_clipped_at, _)) = candidates.last() {
                cursor = Some((*last_clipped_at, last_id.clone()));
            }

            for (article_id, rev, _clipped_at, generation) in candidates {
                if used >= remaining_slots {
                    break;
                }
                if self.is_auto_fulltext_attempted(&feed.id, &article_id, generation) {
                    continue;
                }
                self.mark_auto_fulltext_attempted(&feed.id, &article_id, generation);
                used += 1;

                match self
                    .fetch_article_full_text_auto_resolve(
                        generation,
                        feed.id.clone(),
                        article_id.clone(),
                        rev,
                    )
                    .await
                {
                    Ok(Some((upgraded_rev, upgraded_imgs))) => {
                        if !upgraded_imgs.is_empty() && *queued_images_budget > 0 {
                            let outcome = self.media_queue.enqueue_rss_budgeted(
                                ImageJob {
                                    expected_trash_generation: generation,
                                    article_id,
                                    expected_content_revision: upgraded_rev,
                                    urls: upgraded_imgs,
                                    kind: job_kind.clone(),
                                },
                                *queued_images_budget,
                            );
                            match outcome.result {
                                EnqueueResult::Enqueued => {
                                    *queued_images_budget =
                                        queued_images_budget.saturating_sub(outcome.enqueued_count);
                                    media_queued += outcome.enqueued_count;
                                    if outcome.has_more_not_in_flight {
                                        *media_incomplete = true;
                                    }
                                }
                                EnqueueResult::AlreadyInFlight => {}
                                EnqueueResult::BudgetExhausted
                                | EnqueueResult::QueueFull
                                | EnqueueResult::Closed => {
                                    *media_incomplete = true;
                                }
                            }
                        } else if !upgraded_imgs.is_empty() {
                            *media_incomplete = true;
                        }
                    }
                    Ok(None) | Err(AutoFullTextError::Fallbackable(_)) => {}
                    Err(AutoFullTextError::Database(err)) => {
                        self.unmark_auto_fulltext_attempted(&feed.id, &article_id, generation);
                        return Err(err);
                    }
                }
            }
            if exhausted {
                break;
            }
        }
        Ok(media_queued)
    }

    /// On-demand automatic full-text fetch triggered when opening a summary-only RSS article in
    /// the reader. Strictly enforces subscribed feed opt-in (`enabled = 1 AND fetch_full_text = 1`)
    /// both before touching the network and atomically inside the SQLite write transaction.
    pub async fn fetch_article_full_text_auto_for_reader(
        &self,
        generation: i64,
        article_id: String,

        expected_content_revision: i64,
    ) -> Result<FullTextFetchResult, String> {
        // Even the busy and no-op paths must not hand an old caller a restored article.
        self.db
            .require_active(article_id.clone(), generation)
            .await?;
        let result = self
            .fetch_article_full_text_auto_for_reader_inner(
                generation,
                article_id.clone(),
                expected_content_revision,
            )
            .await;
        self.db.require_active(article_id, generation).await?;
        if result
            .as_ref()
            .is_ok_and(|v| v.article.summary.trash_generation != generation)
        {
            return Err("StaleGeneration".into());
        }
        result
    }

    async fn fetch_article_full_text_auto_for_reader_inner(
        &self,
        generation: i64,
        article_id: String,

        expected_content_revision: i64,
    ) -> Result<FullTextFetchResult, String> {
        let meta = self
            .db
            .get_article_for_full_text_check(article_id.clone())
            .await?
            .ok_or("ArticleUnavailable")?;
        if meta.trash_generation != generation {
            return Err("StaleGeneration".into());
        }
        if meta.frozen && meta.source_type == "rss" {
            return Err("ArticleFrozen".into());
        }
        let Some(feed_id) = self
            .db
            .find_eligible_auto_fulltext_feed_for_article(article_id.clone())
            .await?
        else {
            let current = self
                .db
                .get_article(article_id.clone())
                .await?
                .ok_or_else(|| format!("Article not found: {article_id}"))?;
            return Ok(FullTextFetchResult {
                article: current,
                upgraded: false,
                reason: None,
                media_queued_count: 0,
            });
        };

        match self
            .fetch_article_full_text_auto_resolve(
                generation,
                feed_id.clone(),
                article_id.clone(),
                expected_content_revision,
            )
            .await
        {
            Ok(Some((upgraded_rev, urls))) => {
                let mut media_queued_count = 0usize;
                if !urls.is_empty() {
                    let outcome = self.media_queue.enqueue_rss_budgeted(
                        ImageJob {
                            expected_trash_generation: generation,
                            article_id: article_id.clone(),
                            expected_content_revision: upgraded_rev,
                            urls,
                            kind: MediaJobKind::AutoRss {
                                feed_id: Some(feed_id),
                            },
                        },
                        MAX_IMAGES_PER_ARTICLE,
                    );
                    if outcome.result == EnqueueResult::Enqueued {
                        media_queued_count = outcome.enqueued_count;
                    }
                }
                let updated = self
                    .db
                    .get_article(article_id.clone())
                    .await?
                    .ok_or_else(|| format!("Article not found: {article_id}"))?;
                Ok(FullTextFetchResult {
                    article: updated,
                    upgraded: true,
                    reason: None,
                    media_queued_count,
                })
            }
            Ok(None) => {
                let current = self
                    .db
                    .get_article(article_id.clone())
                    .await?
                    .ok_or_else(|| format!("Article not found: {article_id}"))?;
                Ok(FullTextFetchResult {
                    article: current,
                    upgraded: false,
                    reason: None,
                    media_queued_count: 0,
                })
            }
            Err(AutoFullTextError::Fallbackable(err)) | Err(AutoFullTextError::Database(err)) => {
                Err(sanitize_error_message(&err))
            }
        }
    }

    /// Background automatic full-text fetch bound to a specific subscribed `feed_id`.
    /// Returns:
    /// - `Ok(Some((new_content_revision, final_image_urls)))` when upgraded;
    /// - `Ok(None)` when skipped/not upgraded;
    /// - `Err(AutoFullTextError::Fallbackable(_))` on HTTP/HTML errors (caller may fall back to rev-1 summary);
    /// - `Err(AutoFullTextError::Database(_))` on any SQLite failure (caller MUST abort ETag/success commit).
    async fn fetch_article_full_text_auto_resolve(
        &self,
        generation: i64,
        feed_id: String,
        article_id: String,

        expected_content_revision: i64,
    ) -> Result<Option<(i64, Vec<String>)>, AutoFullTextError> {
        let Some(_guard) = SetLockGuard::try_acquire(
            self.upgrading_articles.clone(),
            format!("{generation}:{article_id}"),
        ) else {
            return Ok(None);
        };

        // Pre-network check #1: verify feed still exists, enabled=1, fetch_full_text=1, and link exists
        if !self
            .db
            .check_feed_auto_fulltext_eligible(feed_id.clone(), article_id.clone())
            .await
            .map_err(AutoFullTextError::Database)?
        {
            return Ok(None);
        }

        // Pre-network check #2: verify article is unedited, un-highlighted RSS at expected revision
        let Some(meta) = self
            .db
            .get_article_for_full_text_check(article_id.clone())
            .await
            .map_err(AutoFullTextError::Database)?
        else {
            return Ok(None);
        };
        if meta.trash_generation != generation
            || meta.frozen
            || meta.source_type != "rss"
            || meta.user_edited
            || meta.highlight_count > 0
            || meta.content_revision != expected_content_revision
        {
            return Ok(None);
        }

        let resp = self
            .fetch_http(
                &meta.original_url,
                SafeHttpOptions {
                    accept: Some(HTML_ACCEPT_HEADER),
                    max_bytes: MAX_FULLTEXT_RAW_HTML_BYTES,
                    ..Default::default()
                },
            )
            .await
            .map_err(AutoFullTextError::Fallbackable)?;

        let SafeHttpResponse::Ok {
            final_url,
            content_type,
            bytes,
            ..
        } = resp
        else {
            return Ok(None);
        };

        let final_url_for_ref = final_url.clone();
        // Stage 1: Decode HTML charset + extract/strip inline `data:` URIs under bounded `parse_sem`,
        // then release permit BEFORE worker I/O.
        let preprocessed = self
            .run_cpu_bounded(move || {
                let decoded = decode_html_bytes(
                    &bytes,
                    content_type.as_deref(),
                    MAX_FULLTEXT_RAW_HTML_BYTES,
                )?;
                preprocess_fulltext_html_inline_data_uris(&decoded)
            })
            .await
            .map_err(AutoFullTextError::Fallbackable)?;

        let html_for_extract = preprocessed.html;
        // Stage 2: Extract via Defuddle worker (outside `parse_sem`) with automatic Rust fallback.
        let converted = match &self.fulltext_backend {
            FullTextBackend::DefuddleWithFallback(worker) => {
                match worker
                    .extract(
                        html_for_extract.clone(),
                        final_url.clone(),
                        ExtractPriority::Auto,
                    )
                    .await
                {
                    Ok(res) => res,
                    Err(worker_err) => {
                        eprintln!(
                            "[kuu] Defuddle auto full-text fallback ({}): {}",
                            sanitize_url_for_log(&final_url),
                            sanitize_error_message(&worker_err)
                        );
                        // Re-verify eligibility BEFORE spending CPU on a second Rust extraction so
                        // paused/deleted/edited/highlighted articles are cancelled cleanly.
                        if !self
                            .db
                            .check_feed_auto_fulltext_eligible(feed_id.clone(), article_id.clone())
                            .await
                            .map_err(AutoFullTextError::Database)?
                        {
                            return Ok(None);
                        }
                        let Some(recheck_meta) = self
                            .db
                            .get_article_for_full_text_check(article_id.clone())
                            .await
                            .map_err(AutoFullTextError::Database)?
                        else {
                            return Ok(None);
                        };
                        if recheck_meta.trash_generation != generation
                            || recheck_meta.frozen
                            || recheck_meta.source_type != "rss"
                            || recheck_meta.user_edited
                            || recheck_meta.highlight_count > 0
                            || recheck_meta.content_revision != expected_content_revision
                        {
                            return Ok(None);
                        }
                        let url_for_rust = final_url.clone();
                        self.run_cpu_bounded(move || {
                            extract_main_html_and_convert(&html_for_extract, &url_for_rust)
                        })
                        .await
                        .map_err(AutoFullTextError::Fallbackable)?
                    }
                }
            }
            FullTextBackend::RustOnly => {
                let url_for_rust = final_url.clone();
                self.run_cpu_bounded(move || {
                    extract_main_html_and_convert(&html_for_extract, &url_for_rust)
                })
                .await
                .map_err(AutoFullTextError::Fallbackable)?
            }
        };

        // Check eligibility before spending the separate image CPU budget.
        if !preprocessed.inline_payloads.is_empty() {
            if !self
                .db
                .check_feed_auto_fulltext_eligible(feed_id.clone(), article_id.clone())
                .await
                .map_err(AutoFullTextError::Database)?
            {
                return Ok(None);
            }
            let Some(recheck_meta) = self
                .db
                .get_article_for_full_text_check(article_id.clone())
                .await
                .map_err(AutoFullTextError::Database)?
            else {
                return Ok(None);
            };
            if recheck_meta.trash_generation != generation
                || recheck_meta.frozen
                || recheck_meta.source_type != "rss"
                || recheck_meta.user_edited
                || recheck_meta.highlight_count > 0
                || recheck_meta.content_revision != expected_content_revision
            {
                return Ok(None);
            }
        }
        let materialized = finalize_fulltext(
            converted,
            preprocessed.inline_prefix,
            preprocessed.inline_payloads,
        )
        .await
        .map_err(AutoFullTextError::Fallbackable)?;
        let urls = materialized.candidates.remote_urls.clone();

        // Final write transaction atomically re-verifies feed state (exists, enabled=1, fetch_full_text=1, link)
        // AND article invariants (RSS, unedited, no highlights, revision match, visible text richer),
        // attaches pre-cached inline images, and seeds rev-2 `article_pending_media` rows in the same commit.
        let outcome = match self
            .db
            .upgrade_full_text_with_candidates(
                generation,
                Some(feed_id),
                article_id.clone(),
                expected_content_revision,
                materialized.markdown,
                String::new(),
                None,
                materialized.candidates,
                Some(final_url_for_ref),
            )
            .await
        {
            Ok(o) => o,
            Err(e) if matches!(e.as_str(), "StaleGeneration" | "ArticleUnavailable") => {
                return Ok(None)
            }
            Err(e) => return Err(AutoFullTextError::Database(e)),
        };

        if !outcome.upgraded {
            return Ok(None);
        }

        // P1-5: Notify open reader views so stale revision can safely sync without waiting for images.
        self.emit_article_content_updated(
            generation,
            &article_id,
            outcome.article.summary.content_revision,
        );
        Ok(Some((outcome.article.summary.content_revision, urls)))
    }

    /// Foreground manual full-text fetch triggered by the user. Still supports unsubscribed RSS articles.
    pub async fn fetch_article_full_text(
        &self,
        generation: i64,
        article_id: String,

        expected_content_revision: i64,
    ) -> Result<FullTextFetchResult, String> {
        // Even the busy and no-op paths must not hand an old caller a restored article.
        self.db
            .require_active(article_id.clone(), generation)
            .await?;
        let result = self
            .fetch_article_full_text_inner(
                generation,
                article_id.clone(),
                expected_content_revision,
            )
            .await;
        self.db.require_active(article_id, generation).await?;
        if result
            .as_ref()
            .is_ok_and(|v| v.article.summary.trash_generation != generation)
        {
            return Err("StaleGeneration".into());
        }
        result
    }

    async fn fetch_article_full_text_inner(
        &self,
        generation: i64,
        article_id: String,

        expected_content_revision: i64,
    ) -> Result<FullTextFetchResult, String> {
        // RAII guard prevents concurrent full-text fetches on the same article.
        let Some(_guard) = SetLockGuard::try_acquire(
            self.upgrading_articles.clone(),
            format!("{generation}:{article_id}"),
        ) else {
            let current = self
                .db
                .get_article(article_id.clone())
                .await?
                .ok_or_else(|| format!("Article not found: {article_id}"))?;
            return Ok(FullTextFetchResult {
                article: current,
                upgraded: false,
                reason: Some("该文章正在抓取全文中，请稍候".to_string()),
                media_queued_count: 0,
            });
        };

        let meta = self
            .db
            .get_article_for_full_text_check(article_id.clone())
            .await?
            .ok_or_else(|| format!("Article not found: {article_id}"))?;

        // Fast pre-check before touching the network (db.upgrade_article_full_text ALSO
        // enforces every check atomically inside the SQLite write transaction).
        if meta.trash_generation != generation {
            return Err("StaleGeneration".into());
        }
        if meta.frozen && meta.source_type == "rss" {
            return Err("ArticleFrozen".into());
        }
        let precheck_reject = if meta.source_type != "rss" {
            Some("仅支持对 RSS 来源文章抓取全文")
        } else if meta.user_edited {
            Some("文章已包含用户编辑，已保留现有正文")
        } else if meta.highlight_count > 0 {
            Some("已有高亮，已保留原文")
        } else if meta.content_revision != expected_content_revision {
            Some("文章正文版本已变化，请刷新后重试")
        } else {
            None
        };

        if let Some(reason) = precheck_reject {
            let current = self
                .db
                .get_article(article_id.clone())
                .await?
                .ok_or_else(|| format!("Article not found: {article_id}"))?;
            return Ok(FullTextFetchResult {
                article: current,
                upgraded: false,
                reason: Some(reason.to_string()),
                media_queued_count: 0,
            });
        }

        let resp = self
            .fetch_http(
                &meta.original_url,
                SafeHttpOptions {
                    accept: Some(HTML_ACCEPT_HEADER),
                    max_bytes: MAX_FULLTEXT_RAW_HTML_BYTES,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                format!(
                    "抓取原文页面失败 ({})：{}",
                    sanitize_url_for_log(&meta.original_url),
                    sanitize_error_message(&e)
                )
            })?;

        let SafeHttpResponse::Ok {
            final_url,
            content_type,
            bytes,
            ..
        } = resp
        else {
            return Err("原文页面返回了意外的 304 状态".to_string());
        };

        let final_url_for_ref = final_url.clone();
        // Stage 1: Decode HTML charset + extract/strip inline `data:` URIs under bounded `parse_sem`,
        // then release permit BEFORE worker I/O.
        let preprocessed = self
            .run_cpu_bounded(move || {
                let decoded = decode_html_bytes(
                    &bytes,
                    content_type.as_deref(),
                    MAX_FULLTEXT_RAW_HTML_BYTES,
                )?;
                preprocess_fulltext_html_inline_data_uris(&decoded)
            })
            .await?;

        let html_for_extract = preprocessed.html;
        // Stage 2: Extract via high-priority Manual Defuddle worker lane, falling back to Rust on failure.
        let converted = match &self.fulltext_backend {
            FullTextBackend::DefuddleWithFallback(worker) => {
                match worker
                    .extract(
                        html_for_extract.clone(),
                        final_url.clone(),
                        ExtractPriority::Manual,
                    )
                    .await
                {
                    Ok(res) => res,
                    Err(worker_err) => {
                        eprintln!(
                            "[kuu] Defuddle manual full-text fallback ({}): {}",
                            sanitize_url_for_log(&final_url),
                            sanitize_error_message(&worker_err)
                        );
                        // Re-check article lock state before running a second Rust extraction.
                        let Some(recheck_meta) = self
                            .db
                            .get_article_for_full_text_check(article_id.clone())
                            .await?
                        else {
                            return Err(format!("Article not found: {article_id}"));
                        };
                        if recheck_meta.trash_generation != generation {
                            return Err("StaleGeneration".into());
                        }
                        if recheck_meta.frozen {
                            return Err("ArticleFrozen".into());
                        }
                        if recheck_meta.source_type != "rss"
                            || recheck_meta.user_edited
                            || recheck_meta.highlight_count > 0
                            || recheck_meta.content_revision != expected_content_revision
                        {
                            let current = self
                                .db
                                .get_article(article_id.clone())
                                .await?
                                .ok_or_else(|| format!("Article not found: {article_id}"))?;
                            return Ok(FullTextFetchResult {
                                article: current,
                                upgraded: false,
                                reason: Some("文章状态已变更，已取消全文覆盖".to_string()),
                                media_queued_count: 0,
                            });
                        }
                        let url_for_rust = final_url.clone();
                        self.run_cpu_bounded(move || {
                            extract_main_html_and_convert(&html_for_extract, &url_for_rust)
                        })
                        .await?
                    }
                }
            }
            FullTextBackend::RustOnly => {
                let url_for_rust = final_url.clone();
                self.run_cpu_bounded(move || {
                    extract_main_html_and_convert(&html_for_extract, &url_for_rust)
                })
                .await?
            }
        };

        // Check eligibility before spending the separate image CPU budget.
        if !preprocessed.inline_payloads.is_empty() {
            let Some(recheck_meta) = self
                .db
                .get_article_for_full_text_check(article_id.clone())
                .await?
            else {
                return Err(format!("Article not found: {article_id}"));
            };
            if recheck_meta.trash_generation != generation {
                return Err("StaleGeneration".into());
            }
            if recheck_meta.frozen {
                return Err("ArticleFrozen".into());
            }
            if recheck_meta.source_type != "rss"
                || recheck_meta.user_edited
                || recheck_meta.highlight_count > 0
                || recheck_meta.content_revision != expected_content_revision
            {
                let current = self
                    .db
                    .get_article(article_id.clone())
                    .await?
                    .ok_or_else(|| format!("Article not found: {article_id}"))?;
                return Ok(FullTextFetchResult {
                    article: current,
                    upgraded: false,
                    reason: Some("文章状态已变更，已取消全文覆盖".to_string()),
                    media_queued_count: 0,
                });
            }
        }
        let materialized = finalize_fulltext(
            converted,
            preprocessed.inline_prefix,
            preprocessed.inline_payloads,
        )
        .await?;
        let urls = materialized.candidates.remote_urls.clone();

        let outcome = self
            .db
            .upgrade_full_text_with_candidates(
                generation,
                None,
                article_id.clone(),
                expected_content_revision,
                materialized.markdown,
                String::new(),
                None,
                materialized.candidates,
                Some(final_url_for_ref),
            )
            .await?;

        let mut media_queued_count = 0usize;
        if outcome.upgraded {
            self.emit_article_content_updated(
                generation,
                &article_id,
                outcome.article.summary.content_revision,
            );
            if !urls.is_empty() {
                let (res, count) = self.media_queue.enqueue_clip_with_count(ImageJob {
                    expected_trash_generation: generation,
                    article_id,
                    expected_content_revision: outcome.article.summary.content_revision,
                    urls,
                    kind: MediaJobKind::Manual,
                });
                if res == EnqueueResult::Enqueued {
                    media_queued_count = count;
                }
            }
        }

        Ok(FullTextFetchResult {
            article: outcome.article,
            upgraded: outcome.upgraded,
            reason: outcome.reason,
            media_queued_count,
        })
    }

    pub async fn import_opml(&self, xml_content: String) -> Result<OpmlImportResult, String> {
        if xml_content.len() > MAX_OPML_BYTES {
            return Err("OPML 文件超过 2 MiB 限制".to_string());
        }

        let outlines = self
            .run_cpu_bounded(move || parse_opml_outlines(&xml_content))
            .await?;

        let mut imported_count = 0usize;
        let mut skipped_duplicate_count = 0usize;
        let mut invalid_count = 0usize;
        let mut errors = Vec::new();
        let mut batch_seen = HashSet::new();

        for outline in outlines {
            if outline.url_exceeded_limit {
                invalid_count += 1;
                if errors.len() < 50 {
                    errors.push(format!(
                        "{}: URL exceeds {MAX_URL_BYTES} byte limit",
                        sanitize_url_for_log(&outline.url)
                    ));
                }
                continue;
            }
            let validated_url = match validate_feed_url(&outline.url) {
                Ok(u) => u,
                Err(e) => {
                    invalid_count += 1;
                    if errors.len() < 50 {
                        errors.push(format!(
                            "{}: {}",
                            sanitize_url_for_log(&outline.url),
                            sanitize_error_message(&e)
                        ));
                    }
                    continue;
                }
            };

            let canonical = match canonicalize_feed_url(&validated_url) {
                Ok(c) => c,
                Err(e) => {
                    invalid_count += 1;
                    if errors.len() < 50 {
                        errors.push(format!(
                            "{}: {}",
                            sanitize_url_for_log(&validated_url),
                            sanitize_error_message(&e)
                        ));
                    }
                    continue;
                }
            };

            if !batch_seen.insert(canonical.clone()) {
                skipped_duplicate_count += 1;
                continue;
            }

            let site_url = outline
                .site_url
                .as_deref()
                .and_then(|s| validate_feed_url(s).ok());

            match self
                .db
                .create_feed(NewFeedRecord {
                    id: None,
                    url: validated_url,
                    canonical_feed_url: canonical,
                    site_url,
                    title: outline.title,
                    description: outline.description,
                    folder: outline.folder,
                    fetch_interval_min: 30,
                    fetch_full_text: false,
                })
                .await
            {
                Ok((_, true)) => skipped_duplicate_count += 1,
                Ok((_, false)) => imported_count += 1,
                Err(e) => {
                    invalid_count += 1;
                    if errors.len() < 50 {
                        errors.push(sanitize_error_message(&e));
                    }
                }
            }
        }

        Ok(OpmlImportResult {
            imported_count,
            skipped_duplicate_count,
            invalid_count,
            errors,
        })
    }

    pub async fn export_opml(&self) -> Result<String, String> {
        let feeds = self.db.list_feeds().await?;
        Ok(export_opml_xml(&feeds))
    }

    async fn parse_feed_bytes_bounded(
        &self,
        bytes: Vec<u8>,
        base_url: String,
        content_type: Option<String>,
    ) -> Result<ParsedFeedBundle, String> {
        self.run_cpu_bounded(move || {
            parse_feed_bytes_safely(&bytes, &base_url, content_type.as_deref())
        })
        .await
    }
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    raw.trim().chars().take(max_chars).collect()
}

// A table, list or emphasis wrapper can consume space after a child image
// was rendered. If the parent would split that token, stop before its opener.
fn slice_markdown_prefix(raw: &str, cap: usize) -> &str {
    let prefix = slice_utf8_prefix(raw, cap);
    if prefix.len() == raw.len() {
        return prefix;
    }
    if let Some(start) = prefix.rfind("![") {
        if !prefix[start..].contains(">)") {
            return &prefix[..start];
        }
    }
    if prefix.ends_with('!') && raw[prefix.len()..].starts_with('[') {
        return &prefix[..prefix.len() - 1];
    }
    prefix
}

fn slice_utf8_prefix(raw: &str, max_bytes: usize) -> &str {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut cut = max_bytes;
    while cut > 0 && !raw.is_char_boundary(cut) {
        cut -= 1;
    }
    &raw[..cut]
}

/// Exponential backoff formula locked by Plan v2.2:
/// `factor = 1 << min(consecutive_errors, 8)`, capped at `max(base, 360)` minutes.
pub fn compute_backoff_minutes(fetch_interval_min: i64, consecutive_errors: i64) -> i64 {
    let base = fetch_interval_min.clamp(5, 1440);
    let errs = consecutive_errors.max(0);
    let factor = 1_i64.checked_shl(errs.min(8) as u32).unwrap_or(256);
    base.saturating_mul(factor).min(base.max(360))
}

pub fn is_feed_due(feed: &FeedRecord, now_ms: i64) -> bool {
    if !feed.item.enabled {
        return false;
    }
    let Some(last_fetched) = feed.item.last_fetched_at else {
        return true;
    };
    let backoff_min =
        compute_backoff_minutes(feed.item.fetch_interval_min, feed.item.consecutive_errors);
    let interval_ms = backoff_min.saturating_mul(60_000);
    now_ms.saturating_sub(last_fetched) >= interval_ms
}

/// Validates a feed URL while preserving its exact original representation (query order & trailing slash).
pub fn validate_feed_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let _ = validate_public_http_url(trimmed)?;
    Ok(trimmed.to_string())
}

/// Canonicalizes a feed URL strictly for deduplication:
/// lowercase scheme/host, strip trailing host dot, strip default port, strip fragment,
/// while preserving path & query parameters untouched.
pub fn canonicalize_feed_url(raw: &str) -> Result<String, String> {
    let mut parsed = validate_public_http_url(raw)?;
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

/// Redacts query string, fragment, and credentials from URLs before persisting errors or logging.
pub fn sanitize_url_for_log(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let had_query = parsed.query().is_some();
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        if had_query {
            format!("{parsed}?[redacted]")
        } else {
            parsed.to_string()
        }
    } else {
        let prefix = trimmed.split('?').next().unwrap_or(trimmed);
        prefix.chars().take(200).collect()
    }
}

fn sanitize_error_message(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    for (idx, token) in msg.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if token.starts_with("http://") || token.starts_with("https://") {
            out.push_str(&sanitize_url_for_log(token));
        } else if let Some(pos) = token.find("http://").or_else(|| token.find("https://")) {
            out.push_str(&token[..pos]);
            let rest = &token[pos..];
            let trimmed_end = rest.trim_end_matches([')', ']', ',', ';', '"']);
            let suffix = &rest[trimmed_end.len()..];
            out.push_str(&sanitize_url_for_log(trimmed_end));
            out.push_str(suffix);
        } else {
            out.push_str(token);
        }
    }
    out
}

/// Decodes raw XML bytes to UTF-8 by inspecting BOM (UTF-32/UTF-16/UTF-8), BOM-less UTF-16
/// patterns, and `<?xml ... encoding="..."?>` declarations. Rewrites any non-UTF-8 XML
/// declaration encoding attribute to `UTF-8` so downstream parsers do not double-decode.
pub fn decode_xml_bytes_to_utf8(raw: &[u8]) -> Result<String, String> {
    if raw.is_empty() {
        return Err("Empty XML payload".to_string());
    }

    // 1. UTF-32 BOM check BEFORE UTF-16LE (UTF-32LE starts with FF FE 00 00)
    if raw.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || raw.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err("Unsupported UTF-32 XML encoding".to_string());
    }

    // 2. UTF-8 BOM
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return std::str::from_utf8(rest)
            .map(|s| s.to_string())
            .map_err(|e| format!("Invalid UTF-8 XML bytes: {e}"));
    }

    // 3. UTF-16LE / UTF-16BE BOM
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        let decoded = decode_utf16_bytes(rest, false)?;
        return Ok(rewrite_xml_decl_encoding_to_utf8(&decoded));
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        let decoded = decode_utf16_bytes(rest, true)?;
        return Ok(rewrite_xml_decl_encoding_to_utf8(&decoded));
    }

    // 4. BOM-less UTF-16LE (`<\0`) or UTF-16BE (`\0<`)
    if raw.len() >= 4 && raw[0] == b'<' && raw[1] == 0 && raw[2] != 0 && raw[3] == 0 {
        let decoded = decode_utf16_bytes(raw, false)?;
        return Ok(rewrite_xml_decl_encoding_to_utf8(&decoded));
    }
    if raw.len() >= 4 && raw[0] == 0 && raw[1] == b'<' && raw[2] == 0 && raw[3] != 0 {
        let decoded = decode_utf16_bytes(raw, true)?;
        return Ok(rewrite_xml_decl_encoding_to_utf8(&decoded));
    }

    // 5. Inspect ASCII header for XML declaration `encoding="..."`
    let header_slice = &raw[..raw.len().min(256)];
    if let Some(enc_label) = extract_xml_decl_encoding(header_slice) {
        let lower = enc_label.to_ascii_lowercase();
        if lower != "utf-8" && lower != "utf8" && lower != "us-ascii" && lower != "ascii" {
            if let Some(encoding) = Encoding::for_label(lower.as_bytes()) {
                let (decoded, _, _) = encoding.decode(raw);
                return Ok(rewrite_xml_decl_encoding_to_utf8(&decoded));
            }
        }
    }

    match std::str::from_utf8(raw) {
        Ok(s) => Ok(s.to_string()),
        Err(_) => {
            let (decoded, _, _) = encoding_rs::UTF_8.decode(raw);
            Ok(decoded.into_owned())
        }
    }
}

fn decode_utf16_bytes(bytes: &[u8], big_endian: bool) -> Result<String, String> {
    if !bytes.len().is_multiple_of(2) {
        return Err("Odd byte length in UTF-16 XML input".to_string());
    }
    let units = bytes.chunks_exact(2).map(|pair| {
        if big_endian {
            u16::from_be_bytes([pair[0], pair[1]])
        } else {
            u16::from_le_bytes([pair[0], pair[1]])
        }
    });
    let mut out = String::with_capacity(bytes.len() / 2);
    for ch_res in char::decode_utf16(units) {
        let ch = ch_res.map_err(|_| "Invalid UTF-16 surrogate in XML".to_string())?;
        out.push(ch);
    }
    Ok(out)
}

fn extract_xml_decl_encoding(header: &[u8]) -> Option<String> {
    let ascii = String::from_utf8_lossy(header);
    let trimmed = ascii.trim_start();
    if !trimmed.starts_with("<?xml") {
        return None;
    }
    let decl_end = trimmed.find("?>")?;
    let decl = &trimmed[..decl_end];
    let lower = decl.to_ascii_lowercase();
    let enc_pos = lower.find("encoding")?;
    let after = decl[enc_pos + "encoding".len()..].trim_start();
    let after_eq = after.strip_prefix('=')?.trim_start();
    let quote = after_eq.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = &after_eq[1..];
    let end_q = rest.find(quote)?;
    Some(rest[..end_q].trim().to_string())
}

fn rewrite_xml_decl_encoding_to_utf8(xml: &str) -> String {
    let trimmed = xml.trim_start();
    let leading_ws_len = xml.len() - trimmed.len();
    if !trimmed.starts_with("<?xml") {
        return xml.to_string();
    }
    let Some(decl_end) = trimmed.find("?>") else {
        return xml.to_string();
    };
    let decl = &trimmed[..decl_end];
    let lower = decl.to_ascii_lowercase();
    let Some(enc_pos) = lower.find("encoding") else {
        return xml.to_string();
    };
    let after = &decl[enc_pos + "encoding".len()..];
    let after_trimmed = after.trim_start();
    let Some(after_eq) = after_trimmed.strip_prefix('=') else {
        return xml.to_string();
    };
    let after_eq_trimmed = after_eq.trim_start();
    let Some(quote) = after_eq_trimmed.chars().next() else {
        return xml.to_string();
    };
    if quote != '"' && quote != '\'' {
        return xml.to_string();
    }
    let val_start_in_trimmed = decl.len() - after_eq_trimmed.len() + 1;
    let Some(val_rel_end) = trimmed[val_start_in_trimmed..decl_end].find(quote) else {
        return xml.to_string();
    };
    let val_end_in_trimmed = val_start_in_trimmed + val_rel_end;
    let mut rebuilt = String::with_capacity(xml.len());
    rebuilt.push_str(&xml[..leading_ws_len + val_start_in_trimmed]);
    rebuilt.push_str("UTF-8");
    rebuilt.push_str(&xml[leading_ws_len + val_end_in_trimmed..]);
    rebuilt
}

/// Streaming pre-tree XML security scanner using `quick-xml`.
/// Rejects ANY `<!DOCTYPE` / `<!ENTITY` declaration (blocks XXE & Billion Laughs),
/// nesting depth > 64, total XML events > 120,000, and item/entry/outline count > 2,000.
pub fn prescan_xml_security(xml_utf8: &str) -> Result<XmlScanStats, String> {
    let mut reader = Reader::from_str(xml_utf8);
    reader.config_mut().check_end_names = false;

    let mut depth = 0usize;
    let mut max_depth = 0usize;
    let mut total_events = 0usize;
    let mut item_count = 0usize;

    loop {
        let ev = reader
            .read_event()
            .map_err(|e| format!("XML security scan rejected malformed XML: {e}"))?;

        total_events += 1;
        if total_events > MAX_XML_EVENTS {
            return Err(format!(
                "XML exceeded event budget ({MAX_XML_EVENTS} events)"
            ));
        }

        match ev {
            Event::DocType(_) => {
                return Err("Rejected XML containing DOCTYPE/DTD declaration".to_string());
            }
            Event::Start(e) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(format!(
                        "XML exceeded maximum nesting depth ({MAX_XML_DEPTH})"
                    ));
                }
                if depth > max_depth {
                    max_depth = depth;
                }
                if is_counted_xml_item_tag(&e) {
                    item_count += 1;
                    if item_count > MAX_XML_ITEMS {
                        return Err(format!(
                            "XML exceeded maximum item count ({MAX_XML_ITEMS})"
                        ));
                    }
                }
            }
            Event::Empty(e) => {
                let d = depth + 1;
                if d > MAX_XML_DEPTH {
                    return Err(format!(
                        "XML exceeded maximum nesting depth ({MAX_XML_DEPTH})"
                    ));
                }
                if d > max_depth {
                    max_depth = d;
                }
                if is_counted_xml_item_tag(&e) {
                    item_count += 1;
                    if item_count > MAX_XML_ITEMS {
                        return Err(format!(
                            "XML exceeded maximum item count ({MAX_XML_ITEMS})"
                        ));
                    }
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok(XmlScanStats {
        max_depth,
        total_events,
        item_count,
    })
}

fn is_counted_xml_item_tag(e: &BytesStart<'_>) -> bool {
    let local = e.local_name();
    let name: &str = local.as_ref();
    name.eq_ignore_ascii_case("item")
        || name.eq_ignore_ascii_case("entry")
        || name.eq_ignore_ascii_case("outline")
}

fn prescan_json_feed_security(json_str: &str) -> Result<(), String> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for ch in json_str.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(format!(
                        "JSON Feed exceeded maximum nesting depth ({MAX_XML_DEPTH})"
                    ));
                }
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }

    let val: serde_json::Value =
        serde_json::from_str(json_str).map_err(|e| format!("Invalid JSON Feed: {e}"))?;
    if let Some(items) = val.get("items").and_then(|v| v.as_array()) {
        if items.len() > MAX_XML_ITEMS {
            return Err(format!(
                "JSON Feed exceeded maximum item count ({MAX_XML_ITEMS})"
            ));
        }
    }
    Ok(())
}

fn parse_feed_bytes_safely(
    raw_bytes: &[u8],
    base_url_str: &str,
    _content_type: Option<&str>,
) -> Result<ParsedFeedBundle, String> {
    if raw_bytes.len() > MAX_HTTP_BODY_BYTES {
        return Err("Feed payload exceeds 5 MiB limit".to_string());
    }
    let decoded = decode_xml_bytes_to_utf8(raw_bytes)?;
    let trimmed = decoded.trim_start();
    if trimmed.is_empty() {
        return Err("Empty feed response".to_string());
    }

    if trimmed.starts_with('{') {
        prescan_json_feed_security(trimmed)?;
    } else {
        prescan_xml_security(&decoded)?;
    }

    let feed = feed_rs::parser::parse(decoded.as_bytes())
        .map_err(|e| format!("Feed parse failed: {e}"))?;

    let feed_base = Url::parse(base_url_str).ok();
    // P0-1: Truncate feed title & description BEFORE cloning into entries (prevents amplification).
    let title = feed
        .title
        .map(|t| strip_html_tags_bounded(&t.content, 4096, MAX_FEED_TITLE_CHARS))
        .unwrap_or_default();
    let description = feed
        .description
        .map(|d| strip_html_tags_bounded(&d.content, 16_384, MAX_FEED_DESCRIPTION_CHARS))
        .unwrap_or_default();

    let site_url = feed
        .links
        .iter()
        .find(|l| {
            let rel_ok = l
                .rel
                .as_deref()
                .map(|r| r.eq_ignore_ascii_case("alternate") || r.is_empty())
                .unwrap_or(true);
            rel_ok && !l.href.trim().is_empty()
        })
        .or_else(|| feed.links.first())
        .and_then(|l| resolve_safe_http_url(&l.href, feed_base.as_ref()))
        .map(|u| u.to_string());

    let site_url_parsed = site_url.as_deref().and_then(|s| Url::parse(s).ok());
    let now_ms = Utc::now().timestamp_millis();

    // P0-1: Strictly enforce MAX_ENTRIES_PER_REFRESH (50) & cumulative 16 MiB Markdown budget.
    let mut parsed_entries = Vec::new();
    let mut cumulative_md_bytes = 0usize;
    for entry in feed.entries.into_iter().take(MAX_ENTRIES_PER_REFRESH) {
        if cumulative_md_bytes >= MAX_TOTAL_FEED_MARKDOWN_BYTES {
            break;
        }
        let remaining_md_budget = (MAX_TOTAL_FEED_MARKDOWN_BYTES - cumulative_md_bytes)
            .min(MAX_MARKDOWN_BYTES);
        if let Some(item) = convert_feed_entry(
            entry,
            &title,
            site_url_parsed.as_ref().or(feed_base.as_ref()),
            now_ms,
            remaining_md_budget,
        ) {
            cumulative_md_bytes = cumulative_md_bytes.saturating_add(item.content_markdown.len());
            parsed_entries.push(item);
        }
    }

    Ok(ParsedFeedBundle {
        title,
        description,
        site_url,
        entries: parsed_entries,
    })
}

fn compute_stable_guid(raw_id: &str, canonical_url: &str) -> String {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        let digest = Sha256::digest(canonical_url.as_bytes());
        format!("sha256:{}", hex::encode(digest))
    } else if trimmed.len() > 512 {
        // P2-4: Hash long GUIDs instead of truncating prefixes to prevent collisions.
        let digest = Sha256::digest(trimmed.as_bytes());
        format!("sha256:{}", hex::encode(digest))
    } else {
        trimmed.to_string()
    }
}

fn convert_feed_entry(
    entry: feed_rs::model::Entry,
    feed_title: &str,
    fallback_base: Option<&Url>,
    now_ms: i64,
    max_markdown_bytes: usize,
) -> Option<ParsedEntryItem> {
    // 1. Resolve entry URL from links (prefer rel="alternate" or none), falling back to permalink guid
    let raw_link = entry
        .links
        .iter()
        .find(|l| {
            let rel_ok = l
                .rel
                .as_deref()
                .map(|r| r.eq_ignore_ascii_case("alternate") || r.is_empty())
                .unwrap_or(true);
            rel_ok && !l.href.trim().is_empty()
        })
        .or_else(|| entry.links.first())
        .map(|l| l.href.trim().to_string())
        .or_else(|| {
            let id_trim = entry.id.trim();
            if id_trim.starts_with("http://") || id_trim.starts_with("https://") {
                Some(id_trim.to_string())
            } else {
                None
            }
        })?;

    let resolved_entry_url = resolve_safe_http_url(&raw_link, fallback_base)?;
    let original_url = resolved_entry_url.to_string();
    let canonical_url = canonicalize_url(&original_url).ok()?;

    // 2. Stable GUID (SHA-256 hashed if > 512 bytes)
    let guid = compute_stable_guid(&entry.id, &canonical_url);

    // 3. Title & Author (truncated BEFORE cloning) & Timestamps
    let title_raw = entry
        .title
        .map(|t| strip_html_tags_bounded(&t.content, 4096, MAX_FEED_TITLE_CHARS))
        .unwrap_or_default();
    let title = if title_raw.trim().is_empty() {
        "无标题文章".to_string()
    } else {
        title_raw
    };

    let author_joined = entry
        .authors
        .into_iter()
        .take(16)
        .map(|p| truncate_chars(&p.name, MAX_AUTHOR_CHARS))
        .filter(|n| !n.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let author_bounded = truncate_chars(&author_joined, MAX_AUTHOR_CHARS);
    let author = if author_bounded.is_empty() {
        None
    } else {
        Some(author_bounded)
    };

    let dt = entry.published.or(entry.updated);
    let published_at = dt.map(|d| d.to_rfc3339());
    let clipped_at = dt
        .map(|d| d.timestamp_millis().clamp(0, now_ms))
        .unwrap_or(now_ms);

    // 4. Cover image from media:content / media:thumbnail / enclosure(image/*)
    let cover_image = extract_entry_cover_image(&entry.media, Some(&resolved_entry_url));

    // 5. Extract body HTML/text and convert to Markdown with images
    let content_body = entry
        .content
        .and_then(|c| c.body)
        .filter(|b| !b.trim().is_empty());
    let has_content_body = content_body.is_some();
    let raw_content = content_body
        .or_else(|| {
            entry
                .summary
                .map(|s| s.content)
                .filter(|b| !b.trim().is_empty())
        })
        .unwrap_or_default();

    let (content_markdown, image_urls) = if raw_content.trim().is_empty() {
        let mut md = String::new();
        let mut imgs = Vec::new();
        if let Some(ref cover) = cover_image {
            md.push_str(&format!("![](<{cover}>)\n\n"));
            imgs.push(cover.clone());
        }
        md.push_str(&title);
        (md, imgs)
    } else if raw_content.len() > MAX_RSS_ENTRY_HTML_BYTES {
        // Strictly enforce pre-tree 512 KiB RSS entry HTML cap; skip oversized hostile entry
        return None;
    } else {
        let converted = html_to_markdown_with_images_budgeted(
            &raw_content,
            Some(&resolved_entry_url),
            MAX_RSS_ENTRY_HTML_BYTES,
            max_markdown_bytes,
            cover_image.as_deref(),
        )
        .ok()?;
        let md = if converted.markdown.trim().is_empty() {
            title.clone()
        } else {
            converted.markdown
        };
        (md, converted.image_urls)
    };

    let excerpt = crate::db::build_excerpt(&content_markdown, None);

    let site_name = if !feed_title.trim().is_empty() {
        Some(truncate_chars(feed_title, MAX_FEED_TITLE_CHARS))
    } else {
        resolved_entry_url
            .host_str()
            .map(|h| truncate_chars(h, MAX_FEED_TITLE_CHARS))
    };

    Some(ParsedEntryItem {
        guid,
        original_url,
        canonical_url,
        title,
        author,
        site_name,
        published_at,
        clipped_at,
        excerpt,
        content_markdown,
        content_html: String::new(),
        image_urls: sanitize_image_candidate_urls(&image_urls, MAX_IMAGES_PER_ARTICLE),
        has_content_body,
    })
}

fn has_summary_prompt(markdown: &str) -> bool {
    let md = markdown.trim_end().to_ascii_lowercase();
    // Match prompts as structural units in both languages. A verb phrase
    // at the end of an ordinary sentence is insufficient.
    let line = md.lines().next_back().unwrap_or_default().trim();
    let label = line.rsplit_once("](").and_then(|(before, after)| {
        if !after.ends_with(')') {
            return None;
        }
        before.rsplit_once('[').map(|(_, label)| label)
    });
    let prompt = label
        .unwrap_or(line)
        .trim_matches([' ', '*', '_', '→', '»', '›', '!', '.', '。', '！']);
    [
        "read more",
        "continue reading",
        "read the rest",
        "阅读更多",
        "继续阅读",
        "阅读全文",
        "查看全文",
        "查看原文",
        "阅读原文",
    ]
    .iter()
    .any(|phrase| {
        prompt.strip_suffix(phrase).is_some_and(|before| {
            before.is_empty()
                || before
                    .trim_end()
                    .ends_with(['…', '—', '–', '·', '|', '。', '？', '！', '：', '»', '→'])
                || before.trim_end().ends_with("...")
        })
    })
}

/// Detects RSS/Atom feeds that publish only short summaries, mixed empty/short stubs,
/// or truncated `<summary>` excerpts, so newly added feeds without an explicit `fetch_full_text`
/// override automatically enable full-text fetching while leaving genuine full-text / linkblog
/// feeds untouched.
fn looks_like_summary_only_feed(entries: &[ParsedEntryItem]) -> bool {
    let n = entries.len();
    if n < 2 {
        return false;
    }
    let mut explicit = 0;
    let mut stubs = 0;
    let mut linked = 0;
    let mut bodies = 0;
    for entry in entries {
        let visible = crate::db::strip_markdown_to_visible_text(&entry.content_markdown);
        let text = visible.trim().to_ascii_lowercase();
        let prompt = has_summary_prompt(&entry.content_markdown);
        let clipped = entry.content_markdown.trim_end().ends_with("[...]")
            || entry.content_markdown.trim_end().ends_with("[…]");
        if prompt || (clipped && text.chars().count() <= 400) {
            explicit += 1;
        }
        if entry.has_content_body {
            bodies += 1;
        }
        if entry.content_markdown.contains("](") {
            linked += 1;
        }
        if !entry.has_content_body
            && (text.is_empty() || text == entry.title.trim().to_ascii_lowercase())
        {
            stubs += 1;
        }
    }
    // Tiny samples require unanimous explicit markers. Natural ellipses and
    // length alone are weak evidence, especially for content-bearing feeds.
    if bodies > 0 {
        // Complete content tags raise the threshold even in a mixed feed.
        return n >= 4 && explicit * 4 >= 3 * n;
    }
    if explicit >= 2 && explicit * 2 >= n && (n >= 4 || explicit == n) {
        return true;
    }
    n >= 5 && bodies == 0 && linked * 2 < n && stubs * 4 >= n * 3
}

fn extract_entry_cover_image(
    media_objects: &[feed_rs::model::MediaObject],
    base_url: Option<&Url>,
) -> Option<String> {
    for obj in media_objects {
        for content in &obj.content {
            let is_image_mime = content
                .content_type
                .as_ref()
                .map(|ct| ct.as_str().to_ascii_lowercase().starts_with("image/"))
                .unwrap_or(false);
            if let Some(ref url) = content.url {
                let raw = url.as_str();
                if is_image_mime || looks_like_image_url(raw) {
                    if let Some(valid) = resolve_safe_http_url(raw, base_url) {
                        return Some(valid.to_string());
                    }
                }
            }
        }
        for thumb in &obj.thumbnails {
            if let Some(valid) = resolve_safe_http_url(&thumb.image.uri, base_url) {
                return Some(valid.to_string());
            }
        }
    }
    None
}

fn looks_like_image_url(raw: &str) -> bool {
    let path = raw
        .split('?')
        .next()
        .unwrap_or(raw)
        .to_ascii_lowercase();
    path.ends_with(".jpg")
        || path.ends_with(".jpeg")
        || path.ends_with(".png")
        || path.ends_with(".webp")
        || path.ends_with(".gif")
}

fn looks_like_html(content_type: Option<&str>, bytes: &[u8]) -> bool {
    if let Some(ct) = content_type {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("text/html") || lower.contains("application/xhtml") {
            return true;
        }
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
    let trimmed = head.trim_start();
    trimmed.starts_with("<!doctype html") || trimmed.starts_with("<html") || trimmed.contains("<head")
}

fn decode_html_bytes(
    raw: &[u8],
    content_type: Option<&str>,
    max_bytes: usize,
) -> Result<String, String> {
    if raw.len() > max_bytes {
        return Err(format!("HTML response exceeds {max_bytes} byte limit"));
    }
    if let Some(ct) = content_type {
        if let Some(charset) = extract_charset_from_content_type(ct) {
            if let Some(enc) = Encoding::for_label(charset.as_bytes()) {
                let (decoded, _, _) = enc.decode(raw);
                return Ok(decoded.into_owned());
            }
        }
    }
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let (decoded, _, _) = encoding_rs::UTF_8.decode(rest);
        return Ok(decoded.into_owned());
    }
    let (decoded, _, _) = encoding_rs::UTF_8.decode(raw);
    Ok(decoded.into_owned())
}

fn extract_charset_from_content_type(ct: &str) -> Option<String> {
    for part in ct.split(';').skip(1) {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("charset=") {
            let val = rest.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Discovers `<link rel="alternate" type="application/rss+xml|application/atom+xml|application/feed+json">`
/// candidates from an HTML document, resolving relative `href`s against `base_url_str`.
pub fn discover_feed_links_from_html(
    raw_html: &str,
    base_url_str: &str,
) -> Result<Vec<String>, String> {
    if raw_html.len() > MAX_HTTP_BODY_BYTES {
        return Err(format!(
            "HTML document exceeds {} byte discovery limit",
            MAX_HTTP_BODY_BYTES
        ));
    }
    let base_url = Url::parse(base_url_str).ok();
    let doc = Html::parse_document(raw_html);
    let sel = Selector::parse("link[rel][href]").map_err(|e| format!("Selector error: {e:?}"))?;

    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for el in doc.select(&sel) {
        let Some(rel) = el.value().attr("rel") else {
            continue;
        };
        if !rel
            .split_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case("alternate"))
        {
            continue;
        }
        let Some(ty) = el.value().attr("type") else {
            continue;
        };
        let mime = ty
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            mime.as_str(),
            "application/rss+xml" | "application/atom+xml" | "application/feed+json"
        ) {
            continue;
        }
        let Some(href) = el.value().attr("href") else {
            continue;
        };
        if let Some(resolved) = resolve_safe_http_url(href, base_url.as_ref()) {
            let url_str = resolved.to_string();
            if validate_feed_url(&url_str).is_ok() && seen.insert(url_str.clone()) {
                found.push(url_str);
            }
        }
    }
    Ok(found)
}

/// Resolves a possibly-relative URL against `base_url` and enforces HTTP(S), no embedded
/// credentials, and <= 2048 byte URL length.
pub fn resolve_safe_http_url(raw: &str, base_url: Option<&Url>) -> Option<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("file:")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
        || trimmed.starts_with('#')
    {
        return None;
    }

    let parsed = match Url::parse(trimmed) {
        Ok(u) => u,
        Err(_) => base_url?.join(trimmed).ok()?,
    };

    if parsed.as_str().len() > MAX_URL_BYTES {
        return None;
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    parsed.host_str()?;
    Some(parsed)
}

fn escape_md_link_url(url: &str) -> String {
    url.replace('(', "%28").replace(')', "%29")
}

/// Formats an image URL using CommonMark angle-bracket destination `![alt](<url>)` so
/// raw unencoded URLs (including parentheses like `a(1).jpg`) stay 100% identical to `media_map` keys.
fn format_md_image(alt: &str, url: &str) -> String {
    let safe_url = url.replace('<', "%3C").replace('>', "%3E");
    format!("![{alt}](<{safe_url}>)")
}

fn sanitize_md_alt(alt: &str) -> String {
    let collapsed: String = alt.split_whitespace().collect::<Vec<_>>().join(" ");
    // Truncate before escaping so a terminal escape pair cannot be split.
    collapsed
        .chars()
        .take(200)
        .collect::<String>()
        .replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

fn strip_html_tags_bounded(raw: &str, max_raw_bytes: usize, max_chars: usize) -> String {
    let bounded = slice_utf8_prefix(raw.trim(), max_raw_bytes);
    if !bounded.contains('<') && !bounded.contains('&') {
        return truncate_chars(bounded, max_chars);
    }
    let frag = Html::parse_fragment(bounded);
    let mut out = String::new();
    let mut chars_written = 0usize;
    let mut last_ws = true;
    for chunk in frag.root_element().text() {
        for ch in chunk.chars() {
            if ch.is_whitespace() {
                if !last_ws {
                    if chars_written >= max_chars {
                        return out.trim_end().to_string();
                    }
                    out.push(' ');
                    chars_written += 1;
                    last_ws = true;
                }
            } else {
                if chars_written >= max_chars {
                    return out.trim_end().to_string();
                }
                out.push(ch);
                chars_written += 1;
                last_ws = false;
            }
        }
    }
    out.trim_end().to_string()
}

fn is_tracking_pixel(el: &scraper::node::Element) -> bool {
    let parse_dim = |name: &str| -> Option<u32> {
        let raw = el.attr(name)?.trim();
        let stripped = raw.strip_suffix("px").unwrap_or(raw).trim();
        stripped.parse::<u32>().ok()
    };
    let w = parse_dim("width");
    let h = parse_dim("height");
    if matches!((w, h), (Some(0..=1), Some(0..=1))) {
        return true;
    }
    if let Some(style) = el.attr("style") {
        let lower: String = style
            .chars()
            .filter(|c| !c.is_whitespace())
            .flat_map(|c| c.to_lowercase())
            .collect();
        if lower.contains("display:none") || lower.contains("visibility:hidden") {
            return true;
        }
    }
    false
}

const MAX_SRCSET_BYTES: usize = 32 * 1024;
const MAX_SRCSET_CANDIDATES: usize = 64;
const PREFERRED_SRCSET_MAX_WIDTH: f64 = 1600.0;
const PREFERRED_SRCSET_MAX_DENSITY: f64 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq)]
enum SrcsetDescriptor {
    Width(f64),
    Density(f64),
}

/// Strict WHATWG HTML Living Standard §2.4.4.3 valid positive finite floating-point number
/// syntax (unsigned): `[0-9]+(\.[0-9]+)?([eE][+-]?[0-9]+)?`, value > 0 and finite.
fn parse_whatwg_positive_float(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let int_start = i;
    while i < len && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == int_start {
        return None;
    }

    if i < len && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return None;
        }
    }

    if i < len && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < len && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return None;
        }
    }

    if i != len {
        return None;
    }
    let val: f64 = s.parse().ok()?;
    if val.is_finite() && val > 0.0 {
        Some(val)
    } else {
        None
    }
}

fn parse_srcset_descriptor(desc: Option<&str>) -> Result<SrcsetDescriptor, ()> {
    let Some(raw) = desc else {
        return Ok(SrcsetDescriptor::Density(1.0));
    };
    let mut tokens = raw.split_ascii_whitespace();
    let Some(tok) = tokens.next() else {
        return Ok(SrcsetDescriptor::Density(1.0));
    };
    // Per WHATWG srcset spec: single ASCII descriptor token with lowercase 'w' or 'x' suffix.
    // Check `is_ascii()` and use `strip_suffix` so multi-byte UTF-8 descriptors never panic.
    if tokens.next().is_some() || tok.len() < 2 || !tok.is_ascii() {
        return Err(());
    }
    if let Some(num_str) = tok.strip_suffix('w') {
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        let width: u32 = num_str.parse().map_err(|_| ())?;
        if width == 0 {
            return Err(());
        }
        Ok(SrcsetDescriptor::Width(width as f64))
    } else if let Some(num_str) = tok.strip_suffix('x') {
        let density = parse_whatwg_positive_float(num_str).ok_or(())?;
        Ok(SrcsetDescriptor::Density(density))
    } else {
        Err(())
    }
}

/// Parses an HTML `srcset` attribute following the WHATWG HTML Living Standard
/// ("Parsing a srcset attribute"): URLs may legally contain unescaped commas
/// (e.g., Substack / Cloudinary / Cloudflare Images `w_1456,c_limit,f_auto,q_auto:good/...`),
/// so commas only separate candidates when trailing a URL token (followed by whitespace/EOF)
/// or at top-level descriptor depth (outside parentheses).
fn parse_srcset_candidates(raw: &str) -> Vec<(&str, Option<&str>)> {
    let was_truncated = raw.len() > MAX_SRCSET_BYTES;
    let input = if was_truncated {
        slice_utf8_prefix(raw, MAX_SRCSET_BYTES)
    } else {
        raw
    };
    let mut out = Vec::new();
    visit_srcset(
        input,
        was_truncated,
        MAX_SRCSET_CANDIDATES,
        |url, desc, _| out.push((&input[url], desc)),
    );
    out
}

fn visit_srcset<'a>(
    input: &'a str,
    was_truncated: bool,
    limit: usize,
    mut visit: impl FnMut(std::ops::Range<usize>, Option<&'a str>, usize),
) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut count = 0;

    while i < len && count < limit {
        // 1. Skip leading ASCII whitespace and stray commas
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }

        // 2. Collect URL token: contiguous non-ASCII-whitespace characters (commas inside URL preserved!)
        let url_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let raw_url = &input[url_start..i];
        if was_truncated && i >= len {
            // Do not emit an artificially truncated half-URL at the 32 KiB boundary.
            break;
        }

        // 3. Trailing commas on the URL token terminate this candidate with default 1x descriptor
        if raw_url.ends_with(',') {
            let trimmed_url = raw_url.trim_end_matches(',');
            if !trimmed_url.is_empty() {
                visit(url_start..url_start + trimmed_url.len(), None, i);
                count += 1;
            }
            continue;
        }

        // 4. Parse descriptors until top-level ',' (ignoring commas inside '(...)') or EOF
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let desc_start = i;
        let mut paren_depth: usize = 0;
        let mut desc_end = i;
        let mut terminated_by_comma = false;
        while i < len {
            let b = bytes[i];
            if b == b'(' {
                paren_depth = paren_depth.saturating_add(1);
                i += 1;
                desc_end = i;
            } else if b == b')' {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
                desc_end = i;
            } else if b == b',' && paren_depth == 0 {
                desc_end = i;
                i += 1; // consume candidate separator comma
                terminated_by_comma = true;
                break;
            } else {
                i += 1;
                desc_end = i;
            }
        }
        if was_truncated && !terminated_by_comma && i >= len {
            // Descriptor may have been cut at the 32 KiB boundary; skip partial trailing candidate.
            break;
        }
        let desc_slice = input[desc_start..desc_end].trim();
        let desc_opt = if desc_slice.is_empty() {
            None
        } else {
            Some(desc_slice)
        };
        if !raw_url.is_empty() {
            visit(url_start..url_start + raw_url.len(), desc_opt, i);
            count += 1;
        }
    }
}

fn pick_best_srcset_candidate(srcset: &str, base_url: Option<&Url>) -> Option<Url> {
    let mut inline = None;
    let mut best_width_under_cap: Option<(f64, Url)> = None;
    let mut best_width_over_cap: Option<(f64, Url)> = None;
    let mut best_density_under_cap: Option<(f64, Url)> = None;
    let mut best_density_over_cap: Option<(f64, Url)> = None;

    for (url_part, desc_opt) in parse_srcset_candidates(srcset) {
        let Ok(desc) = parse_srcset_descriptor(desc_opt) else {
            continue;
        };
        let Some(resolved) = resolve_safe_http_url(url_part, base_url) else {
            continue;
        };
        if is_kuu_inline_url(resolved.as_str()) {
            inline.get_or_insert(resolved);
            continue;
        }
        if !is_remote_image_candidate(resolved.as_str()) {
            continue;
        }
        match desc {
            SrcsetDescriptor::Width(w) => {
                if w <= PREFERRED_SRCSET_MAX_WIDTH {
                    if best_width_under_cap.as_ref().map(|(s, _)| w > *s).unwrap_or(true) {
                        best_width_under_cap = Some((w, resolved));
                    }
                } else if best_width_over_cap.as_ref().map(|(s, _)| w < *s).unwrap_or(true) {
                    best_width_over_cap = Some((w, resolved));
                }
            }
            SrcsetDescriptor::Density(d) => {
                if d <= PREFERRED_SRCSET_MAX_DENSITY {
                    if best_density_under_cap
                        .as_ref()
                        .map(|(s, _)| d > *s)
                        .unwrap_or(true)
                    {
                        best_density_under_cap = Some((d, resolved));
                    }
                } else if best_density_over_cap
                    .as_ref()
                    .map(|(s, _)| d < *s)
                    .unwrap_or(true)
                {
                    best_density_over_cap = Some((d, resolved));
                }
            }
        }
    }

    best_width_under_cap
        .or(best_width_over_cap)
        .or(best_density_under_cap)
        .or(best_density_over_cap)
        .map(|(_, u)| u)
        .or(inline)
}

const LAZY_IMAGE_ATTRS: &[&str] = &[
    "data-actualsrc",
    "data-original",
    "data-src",
    "data-lazy-src",
    "data-url",
    "data-echo",
];
const SRCSET_ATTRS: &[&str] = &["data-srcset", "data-lazy-srcset", "srcset"];

fn extract_img_element_url(el: &scraper::node::Element, base_url: Option<&Url>) -> Option<Url> {
    // Preprocessing turns data: into a temporary HTTP URL. Always defer it
    // until the lazy, srcset and plain src remote candidates are exhausted.
    let mut inline = None;
    for attr in LAZY_IMAGE_ATTRS
        .iter()
        .chain(SRCSET_ATTRS)
        .copied()
        .chain(["src"])
    {
        let Some(value) = el.attr(attr) else {
            continue;
        };
        let candidate = if SRCSET_ATTRS.contains(&attr) {
            pick_best_srcset_candidate(value, base_url)
        } else {
            resolve_safe_http_url(value, base_url)
        };
        if let Some(url) = candidate {
            if is_kuu_inline_url(url.as_str()) {
                inline.get_or_insert(url);
            } else if is_remote_image_candidate(url.as_str()) {
                return Some(url);
            }
        }
    }
    inline
}

#[derive(Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(usize),
}

struct MarkdownConverter<'a> {
    base_url: Option<&'a Url>,
    out: String,
    max_output_bytes: usize,
    node_count: usize,
    image_urls: Vec<String>,
    seen_images: HashSet<String>,
    slots: ImageSlots,
    list_stack: Vec<ListKind>,
    strip_boilerplate: bool,
}

impl<'a> MarkdownConverter<'a> {
    fn new(base_url: Option<&'a Url>, strip_boilerplate: bool, max_output_bytes: usize) -> Self {
        let cap = max_output_bytes.min(MAX_MARKDOWN_BYTES);
        Self {
            base_url,
            out: String::with_capacity(cap.min(4096)),
            max_output_bytes: cap,
            node_count: 0,
            image_urls: Vec::new(),
            seen_images: HashSet::new(),
            slots: if strip_boilerplate {
                ImageSlots::fresh()
            } else {
                ImageSlots::default()
            },
            list_stack: Vec::new(),
            strip_boilerplate,
        }
    }

    fn remaining_output_bytes(&self) -> usize {
        self.max_output_bytes.saturating_sub(self.out.len())
    }

    fn budget_exceeded(&self) -> bool {
        self.node_count >= MAX_DOM_NODES || self.out.len() >= self.max_output_bytes
    }

    fn push_str(&mut self, s: &str) {
        if s.is_empty() || self.out.len() >= self.max_output_bytes {
            return;
        }
        let remaining = self.max_output_bytes - self.out.len();
        if s.len() <= remaining {
            self.out.push_str(s);
        } else {
            self.out.push_str(self.slots.bounded(s, remaining));
        }
    }

    fn ensure_blank_line(&mut self) {
        if self.out.is_empty() {
            return;
        }
        if self.out.ends_with("\n\n") {
            return;
        }
        if self.out.ends_with('\n') {
            self.push_str("\n");
        } else {
            self.push_str("\n\n");
        }
    }

    fn ensure_newline(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.push_str("\n");
        }
    }

    fn push_image(&mut self, alt: &str, url: String) {
        if self.strip_boilerplate {
            let marker = self.slots.insert(alt, url);
            if marker.len() <= self.remaining_output_bytes() {
                self.out.push_str(&marker);
            }
            return;
        }
        let token = format_md_image(&sanitize_md_alt(alt), &url);
        self.ensure_blank_line();
        if token.len() > self.remaining_output_bytes() {
            return;
        }
        self.out.push_str(&token);
        self.ensure_blank_line();
        if self.image_urls.len() < MAX_IMAGES_PER_ARTICLE
            && is_remote_image_candidate(&url)
            && self.seen_images.insert(url.clone())
        {
            self.image_urls.push(url);
        }
    }

    fn walk_children(&mut self, node: NodeRef<'_, Node>, depth: usize) {
        if depth > MAX_DOM_DEPTH || self.budget_exceeded() {
            return;
        }
        for child in node.children() {
            if self.budget_exceeded() {
                break;
            }
            self.walk_node(child, depth + 1);
        }
    }

    fn walk_node(&mut self, node: NodeRef<'_, Node>, depth: usize) {
        if depth > MAX_DOM_DEPTH || self.budget_exceeded() {
            return;
        }
        self.node_count += 1;

        match node.value() {
            Node::Text(text) => {
                let collapsed = collapse_inline_whitespace(text);
                if collapsed.is_empty() {
                    return;
                }
                if collapsed == " "
                    && (self.out.is_empty()
                        || self.out.ends_with(' ')
                        || self.out.ends_with('\n'))
                {
                    return;
                }
                self.push_str(&collapsed);
            }
            Node::Element(el) => {
                let tag = el.name().to_ascii_lowercase();
                if is_ignored_non_content_tag(&tag) {
                    return;
                }
                if self.strip_boilerplate && is_boilerplate_element(el, &tag) {
                    return;
                }

                match tag.as_str() {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let hashes = match tag.as_str() {
                            "h1" => "#",
                            "h2" => "##",
                            "h3" => "###",
                            // Map h4/h5/h6 -> #### for markdownRenderer.ts paragraph numbering
                            _ => "####",
                        };
                        let inner = self.collect_inline_text(node, depth);
                        let trimmed = inner.trim();
                        if !trimmed.is_empty() {
                            self.ensure_blank_line();
                            self.push_str(hashes);
                            self.push_str(" ");
                            self.push_str(trimmed);
                            self.ensure_blank_line();
                        }
                    }
                    "p" => {
                        self.ensure_blank_line();
                        let start_len = self.out.len();
                        self.walk_children(node, depth);
                        if self.out.len() > start_len {
                            self.ensure_blank_line();
                        }
                    }
                    "br" => {
                        self.push_str("  \n");
                    }
                    "hr" => {
                        self.ensure_blank_line();
                        self.push_str("---");
                        self.ensure_blank_line();
                    }
                    "blockquote" => {
                        let sub = self.render_subtree(node, depth);
                        let trimmed = sub.trim();
                        if !trimmed.is_empty() {
                            self.ensure_blank_line();
                            for (i, line) in trimmed.lines().enumerate() {
                                if self.budget_exceeded() {
                                    break;
                                }
                                if i > 0 {
                                    self.push_str("\n");
                                }
                                if line.trim().is_empty() {
                                    self.push_str(">");
                                } else {
                                    self.push_str("> ");
                                    self.push_str(line);
                                }
                            }
                            self.ensure_blank_line();
                        }
                    }
                    "ul" => {
                        if self.list_stack.is_empty() {
                            self.ensure_blank_line();
                        } else {
                            self.ensure_newline();
                        }
                        self.list_stack.push(ListKind::Unordered);
                        self.walk_children(node, depth);
                        self.list_stack.pop();
                        if self.list_stack.is_empty() {
                            self.ensure_blank_line();
                        }
                    }
                    "ol" => {
                        if self.list_stack.is_empty() {
                            self.ensure_blank_line();
                        } else {
                            self.ensure_newline();
                        }
                        let start_num = el
                            .attr("start")
                            .and_then(|s| s.trim().parse::<usize>().ok())
                            .unwrap_or(1)
                            .max(1);
                        self.list_stack.push(ListKind::Ordered(start_num));
                        self.walk_children(node, depth);
                        self.list_stack.pop();
                        if self.list_stack.is_empty() {
                            self.ensure_blank_line();
                        }
                    }
                    "li" => {
                        self.ensure_newline();
                        let indent = "  ".repeat(self.list_stack.len().saturating_sub(1));
                        let marker = match self.list_stack.last_mut() {
                            Some(ListKind::Ordered(n)) => {
                                let cur = *n;
                                *n += 1;
                                format!("{cur}. ")
                            }
                            _ => "- ".to_string(),
                        };
                        let sub = self.render_subtree(node, depth);
                        let trimmed = sub.trim();
                        if !trimmed.is_empty() {
                            let mut lines = trimmed.lines();
                            if let Some(first) = lines.next() {
                                self.push_str(&indent);
                                self.push_str(&marker);
                                self.push_str(first);
                                self.push_str("\n");
                            }
                            let cont_indent = format!("{indent}{}", " ".repeat(marker.len()));
                            for line in lines {
                                if self.budget_exceeded() {
                                    break;
                                }
                                if line.trim().is_empty() {
                                    self.push_str("\n");
                                } else {
                                    self.push_str(&cont_indent);
                                    self.push_str(line);
                                    self.push_str("\n");
                                }
                            }
                        }
                    }
                    "pre" => {
                        let budget = self.remaining_output_bytes();
                        let (lang, code_text) = extract_pre_code_block(node, depth, budget);
                        let code_trimmed = code_text.trim_matches('\n');
                        if !code_trimmed.is_empty() {
                            self.ensure_blank_line();
                            let fence = choose_code_fence(code_trimmed);
                            self.push_str(&fence);
                            if let Some(l) = lang {
                                self.push_str(&l);
                            }
                            self.push_str("\n");
                            self.push_str(code_trimmed);
                            self.push_str("\n");
                            self.push_str(&fence);
                            self.ensure_blank_line();
                        }
                    }
                    "code" => {
                        let budget = self.remaining_output_bytes();
                        let raw = collect_raw_text(node, depth, budget);
                        let trimmed = raw.trim();
                        if !trimmed.is_empty() {
                            if trimmed.contains('`') {
                                self.push_str("`` ");
                                self.push_str(trimmed);
                                self.push_str(" ``");
                            } else {
                                self.push_str("`");
                                self.push_str(trimmed);
                                self.push_str("`");
                            }
                        }
                    }
                    "strong" | "b" => {
                        let inner = self.collect_inline_text(node, depth);
                        let trimmed = inner.trim();
                        if !trimmed.is_empty() {
                            if inner.starts_with(' ') && !self.out.ends_with([' ', '\n']) {
                                self.push_str(" ");
                            }
                            self.push_str("**");
                            self.push_str(trimmed);
                            self.push_str("**");
                            if inner.ends_with(' ') {
                                self.push_str(" ");
                            }
                        }
                    }
                    "em" | "i" => {
                        let inner = self.collect_inline_text(node, depth);
                        let trimmed = inner.trim();
                        if !trimmed.is_empty() {
                            if inner.starts_with(' ') && !self.out.ends_with([' ', '\n']) {
                                self.push_str(" ");
                            }
                            self.push_str("*");
                            self.push_str(trimmed);
                            self.push_str("*");
                            if inner.ends_with(' ') {
                                self.push_str(" ");
                            }
                        }
                    }
                    "del" | "s" | "strike" => {
                        let inner = self.collect_inline_text(node, depth);
                        let trimmed = inner.trim();
                        if !trimmed.is_empty() {
                            self.push_str("~~");
                            self.push_str(trimmed);
                            self.push_str("~~");
                        }
                    }
                    "a" => {
                        let inner = self.collect_inline_text(node, depth);
                        let trimmed = inner.trim();
                        let safe_href = el
                            .attr("href")
                            .and_then(|h| resolve_safe_http_url(h, self.base_url));

                        if let Some(href_url) = safe_href {
                            if trimmed.is_empty() {
                                // Empty anchor text: ignore empty icon link
                            } else if trimmed.starts_with("![") {
                                // Image wrapped inside link: keep clean image syntax
                                self.push_str(trimmed);
                            } else {
                                let label = trimmed.replace('[', "\\[").replace(']', "\\]");
                                self.push_str("[");
                                self.push_str(&label);
                                self.push_str("](");
                                self.push_str(&escape_md_link_url(href_url.as_str()));
                                self.push_str(")");
                            }
                        } else if !trimmed.is_empty() {
                            // Disallowed / oversized href: strip link, keep plain text
                            self.push_str(trimmed);
                        }
                    }
                    "img" => {
                        if is_tracking_pixel(el) {
                            return;
                        }
                        if let Some(img_url) = extract_img_element_url(el, self.base_url) {
                            let url_str = img_url.to_string();
                            self.push_image(el.attr("alt").unwrap_or(""), url_str);
                        }
                    }
                    "picture" => {
                        // One picture represents one image. A deferred inline
                        // placeholder cannot mask a usable remote source.
                        let mut fallback = None;
                        let mut alt = "";
                        let mut source = None;
                        for child in node.children() {
                            let Node::Element(el) = child.value() else {
                                continue;
                            };
                            match el.name() {
                                "img" if !is_tracking_pixel(el) => {
                                    alt = el.attr("alt").unwrap_or("");
                                    fallback = extract_img_element_url(el, self.base_url);
                                    break;
                                }
                                "source" => {
                                    if let Some(url) = extract_img_element_url(el, self.base_url) {
                                        if source.as_ref().is_none_or(|prev: &Url| {
                                            is_kuu_inline_url(prev.as_str())
                                        }) {
                                            source = Some(url);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let Some(url) = fallback
                            .as_ref()
                            .filter(|u| !is_kuu_inline_url(u.as_str()))
                            .or(source.as_ref())
                            .or(fallback.as_ref())
                        {
                            self.push_image(alt, url.to_string());
                        }
                    }
                    "table" => {
                        self.render_table_into_output(node, depth);
                    }
                    "figure" | "section" | "article" | "div" | "main" | "figcaption" => {
                        let start_len = self.out.len();
                        self.walk_children(node, depth);
                        if self.out.len() > start_len
                            && matches!(tag.as_str(), "figure" | "figcaption")
                        {
                            self.ensure_blank_line();
                        }
                    }
                    _ => {
                        self.walk_children(node, depth);
                    }
                }
            }
            Node::Document | Node::Fragment => {
                self.walk_children(node, depth);
            }
            _ => {}
        }
    }

    fn collect_inline_text(&mut self, node: NodeRef<'_, Node>, depth: usize) -> String {
        let sub_budget = self.remaining_output_bytes();
        let mut sub = MarkdownConverter {
            base_url: self.base_url,
            out: String::new(),
            max_output_bytes: sub_budget,
            node_count: self.node_count,
            image_urls: std::mem::take(&mut self.image_urls),
            seen_images: std::mem::take(&mut self.seen_images),
            slots: std::mem::take(&mut self.slots),
            list_stack: Vec::new(),
            strip_boilerplate: self.strip_boilerplate,
        };
        sub.walk_children(node, depth);
        self.node_count = sub.node_count;
        self.image_urls = sub.image_urls;
        self.seen_images = sub.seen_images;
        self.slots = sub.slots;
        sub.out
    }

    fn render_subtree(&mut self, node: NodeRef<'_, Node>, depth: usize) -> String {
        let sub_budget = self.remaining_output_bytes();
        let mut sub = MarkdownConverter {
            base_url: self.base_url,
            out: String::new(),
            max_output_bytes: sub_budget,
            node_count: self.node_count,
            image_urls: std::mem::take(&mut self.image_urls),
            seen_images: std::mem::take(&mut self.seen_images),
            slots: std::mem::take(&mut self.slots),
            list_stack: self.list_stack.clone(),
            strip_boilerplate: self.strip_boilerplate,
        };
        sub.walk_children(node, depth);
        self.node_count = sub.node_count;
        self.image_urls = sub.image_urls;
        self.seen_images = sub.seen_images;
        self.slots = sub.slots;
        sub.out
    }

    /// P0-1: Streaming budgeted GFM table renderer. Enforces MAX_TABLE_CELLS (2000) and
    /// checks remaining output bytes per row directly into `self.out` without building an
    /// unbounded intermediate table string.
    fn render_table_into_output(&mut self, table_node: NodeRef<'_, Node>, depth: usize) {
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut total_cells = 0usize;
        let mut collected_bytes = 0usize;
        let max_table_bytes = self.remaining_output_bytes();
        self.collect_table_rows(
            table_node,
            depth,
            &mut rows,
            &mut total_cells,
            &mut collected_bytes,
            max_table_bytes,
        );
        rows.retain(|r| r.iter().any(|cell| !cell.is_empty()));
        if rows.is_empty() {
            return;
        }
        let col_count = rows.iter().map(|r| r.len()).max().unwrap_or(0).min(64);
        if col_count == 0 {
            return;
        }

        self.ensure_blank_line();
        for (idx, mut row) in rows.into_iter().enumerate() {
            if self.out.len() >= self.max_output_bytes {
                break;
            }
            if row.len() > col_count {
                row.truncate(col_count);
            } else if row.len() < col_count {
                row.resize(col_count, String::new());
            }
            self.push_str("| ");
            for (c_idx, cell) in row.iter().enumerate() {
                if self.out.len() >= self.max_output_bytes {
                    break;
                }
                if c_idx > 0 {
                    self.push_str(" | ");
                }
                self.push_str(cell);
            }
            self.push_str(" |\n");
            if idx == 0 && self.out.len() < self.max_output_bytes {
                self.push_str("| ");
                for c_idx in 0..col_count {
                    if c_idx > 0 {
                        self.push_str(" | ");
                    }
                    self.push_str("---");
                }
                self.push_str(" |\n");
            }
        }
        self.ensure_blank_line();
    }

    fn collect_table_rows(
        &mut self,
        node: NodeRef<'_, Node>,
        depth: usize,
        rows: &mut Vec<Vec<String>>,
        total_cells: &mut usize,
        collected_bytes: &mut usize,
        max_table_bytes: usize,
    ) {
        if depth > MAX_DOM_DEPTH
            || self.budget_exceeded()
            || *total_cells >= MAX_TABLE_CELLS
            || *collected_bytes >= max_table_bytes
        {
            return;
        }
        for child in node.children() {
            if self.budget_exceeded()
                || *total_cells >= MAX_TABLE_CELLS
                || *collected_bytes >= max_table_bytes
            {
                break;
            }
            if let Node::Element(el) = child.value() {
                let tag = el.name().to_ascii_lowercase();
                match tag.as_str() {
                    "thead" | "tbody" | "tfoot" => {
                        self.collect_table_rows(
                            child,
                            depth + 1,
                            rows,
                            total_cells,
                            collected_bytes,
                            max_table_bytes,
                        );
                    }
                    "tr" => {
                        let mut cells = Vec::new();
                        for cell in child.children() {
                            if *total_cells >= MAX_TABLE_CELLS
                                || *collected_bytes >= max_table_bytes
                                || self.budget_exceeded()
                            {
                                break;
                            }
                            if let Node::Element(cell_el) = cell.value() {
                                let ctag = cell_el.name().to_ascii_lowercase();
                                if ctag == "th" || ctag == "td" {
                                    *total_cells += 1;
                                    let raw = self.collect_inline_text(cell, depth + 2);
                                    let single_line = raw
                                        .split_whitespace()
                                        .collect::<Vec<_>>()
                                        .join(" ")
                                        .replace('|', "\\|");
                                    let remain = max_table_bytes.saturating_sub(*collected_bytes);
                                    let bounded_cell =
                                        self.slots.bounded(&single_line, remain).to_string();
                                    *collected_bytes = collected_bytes
                                        .saturating_add(bounded_cell.len().saturating_add(4));
                                    cells.push(bounded_cell);
                                }
                            }
                        }
                        if !cells.is_empty() {
                            rows.push(cells);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn collapse_inline_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_was_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !last_was_ws {
                out.push(' ');
                last_was_ws = true;
            }
        } else {
            out.push(ch);
            last_was_ws = false;
        }
    }
    out
}

fn collect_raw_text(node: NodeRef<'_, Node>, depth: usize, max_bytes: usize) -> String {
    let mut out = String::new();
    let cap = max_bytes.min(MAX_MARKDOWN_BYTES);
    fn rec(n: NodeRef<'_, Node>, d: usize, cap: usize, out: &mut String) {
        if d > MAX_DOM_DEPTH || out.len() >= cap {
            return;
        }
        match n.value() {
            Node::Text(t) => {
                let rem = cap.saturating_sub(out.len());
                out.push_str(slice_utf8_prefix(t, rem));
            }
            Node::Element(el) if el.name().eq_ignore_ascii_case("br") => {
                if out.len() < cap {
                    out.push('\n');
                }
            }
            _ => {
                for c in n.children() {
                    if out.len() >= cap {
                        break;
                    }
                    rec(c, d + 1, cap, out);
                }
            }
        }
    }
    rec(node, depth, cap, &mut out);
    out
}

fn extract_lang_from_class(class_attr: Option<&str>) -> Option<String> {
    let raw = class_attr?;
    for tok in raw.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        let cand = lower
            .strip_prefix("language-")
            .or_else(|| lower.strip_prefix("lang-"));
        if let Some(lang) = cand {
            let clean: String = lang
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '#'))
                .take(32)
                .collect();
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    None
}

fn extract_pre_code_block(
    pre_node: NodeRef<'_, Node>,
    depth: usize,
    max_bytes: usize,
) -> (Option<String>, String) {
    let mut lang = if let Node::Element(el) = pre_node.value() {
        extract_lang_from_class(el.attr("class"))
    } else {
        None
    };

    for child in pre_node.children() {
        if let Node::Element(el) = child.value() {
            if el.name().eq_ignore_ascii_case("code") {
                if lang.is_none() {
                    lang = extract_lang_from_class(el.attr("class"));
                }
                return (lang, collect_raw_text(child, depth + 1, max_bytes));
            }
        }
    }
    (lang, collect_raw_text(pre_node, depth, max_bytes))
}

fn choose_code_fence(code: &str) -> String {
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for ch in code.chars() {
        if ch == '`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

fn is_ignored_non_content_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "iframe"
            | "noscript"
            | "svg"
            | "form"
            | "button"
            | "input"
            | "select"
            | "textarea"
            | "canvas"
            | "template"
            | "object"
            | "embed"
            | "applet"
            | "head"
    )
}

fn is_boilerplate_element(el: &scraper::node::Element, tag: &str) -> bool {
    if matches!(tag, "nav" | "header" | "footer" | "aside") {
        return true;
    }
    if let Some(role) = el.attr("role") {
        if matches!(
            role.to_ascii_lowercase().as_str(),
            "navigation" | "banner" | "contentinfo" | "complementary" | "search"
        ) {
            return true;
        }
    }
    let id_and_class = format!(
        "{} {}",
        el.attr("id").unwrap_or(""),
        el.attr("class").unwrap_or("")
    )
    .to_ascii_lowercase();
    for tok in id_and_class.split_whitespace() {
        if matches!(
            tok,
            "sidebar"
                | "comments"
                | "comment-list"
                | "comment-section"
                | "comment-box"
                | "comment-form"
                | "post-comments"
                | "disqus"
                | "disqus_thread"
                | "related-post"
                | "related-posts"
                | "share-button"
                | "share-buttons"
                | "social-share"
                | "breadcrumb"
                | "breadcrumbs"
                | "newsletter-signup"
                | "cookie-banner"
                | "paginav"
                | "post-meta"
                | "post-tags"
                | "post-nav"
                | "table-of-contents"
                | "toc"
        ) {
            return true;
        }
        if tok.starts_with("comment-")
            || tok.ends_with("-comments")
            || tok.contains("disqus")
            || tok.contains("cookie-banner")
            || tok.contains("newsletter-signup")
            || tok.contains("social-share")
            || tok.contains("share-button")
            || tok.contains("related-post")
        {
            return true;
        }
        if tag == "a" && matches!(tok, "headerlink" | "anchor") {
            return true;
        }
    }
    false
}

fn normalize_markdown_whitespace(raw: &str, max_bytes: usize) -> String {
    let lf = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(lf.len().min(max_bytes));
    let mut fence_state: Option<(u8, usize)> = None;
    let mut blank_run = 0usize;

    for line in lf.lines() {
        if out.len() >= max_bytes {
            break;
        }
        let trimmed_start = line.trim_start();
        if let Some((fch, flen)) = fence_state {
            let trimmed = trimmed_start.trim_end();
            let run = trimmed.bytes().take_while(|&b| b == fch).count();
            if run >= flen && run == trimmed.len() {
                fence_state = None;
                blank_run = 0;
                out.push_str(line);
                out.push('\n');
                continue;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        } else if let Some(first) = trimmed_start.bytes().next() {
            if first == b'`' || first == b'~' {
                let run = trimmed_start.bytes().take_while(|&b| b == first).count();
                let info = &trimmed_start[run..];
                if run >= 3 && !(first == b'`' && info.contains('`')) {
                    fence_state = Some((first, run));
                    blank_run = 0;
                    out.push_str(line);
                    out.push('\n');
                    continue;
                }
            }
        }

        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }

    let trimmed = out.trim();
    slice_utf8_prefix(trimmed, max_bytes).to_string()
}

/// Converts HTML to Markdown while extracting deduplicated, safe image URLs and enforcing
/// strict pre-tree size, DOM depth (<= 64), DOM node (<= 25,000), and output size (<= 2 MiB) budgets.
pub fn html_to_markdown_with_images(
    raw_html: &str,
    base_url: Option<&Url>,
    max_html_bytes: usize,
    cover_image_url: Option<&str>,
) -> Result<ConvertedMarkdown, String> {
    html_to_markdown_with_images_budgeted(
        raw_html,
        base_url,
        max_html_bytes,
        MAX_MARKDOWN_BYTES,
        cover_image_url,
    )
}

fn html_to_markdown_with_images_budgeted(
    raw_html: &str,
    base_url: Option<&Url>,
    max_html_bytes: usize,
    max_markdown_bytes: usize,
    cover_image_url: Option<&str>,
) -> Result<ConvertedMarkdown, String> {
    if raw_html.len() > max_html_bytes {
        return Err(format!(
            "HTML exceeds size budget ({} > {} bytes)",
            raw_html.len(),
            max_html_bytes
        ));
    }

    let cap = max_markdown_bytes.min(MAX_MARKDOWN_BYTES);
    let fragment = Html::parse_fragment(raw_html);
    let mut conv = MarkdownConverter::new(base_url, false, cap);
    conv.walk_node(fragment.tree.root(), 0);

    let mut markdown = normalize_markdown_whitespace(&conv.out, cap);
    let mut image_urls = conv.image_urls;

    if let Some(raw_cover) = cover_image_url {
        if let Some(resolved_cover) = resolve_safe_http_url(raw_cover, base_url) {
            let cover_str = resolved_cover.to_string();
            if is_remote_image_candidate(&cover_str) && !conv.seen_images.contains(&cover_str) {
                let prefix = format_md_image("", &cover_str);
                markdown = if markdown.is_empty() {
                    prefix
                } else {
                    slice_markdown_prefix(&format!("{prefix}\n\n{markdown}"), cap).to_string()
                };
                image_urls.insert(0, cover_str);
                image_urls.truncate(MAX_IMAGES_PER_ARTICLE);
            }
        }
    }

    Ok(ConvertedMarkdown {
        markdown,
        image_urls,
        slots: conv.slots,
    })
}

pub(crate) struct PreprocessedFullTextHtml {
    pub(crate) html: String,
    pub(crate) inline_prefix: String,
    pub(crate) inline_payloads: HashMap<String, String>,
}

pub(crate) struct MaterializedFullText {
    pub(crate) markdown: String,
    pub(crate) candidates: FullTextMedia,
}

fn skip_space(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
        i += 1;
    }
    i
}

// Stream through tags and attribute values; never search arbitrary text for "data:".
// All byte offsets used to slice strings are ASCII delimiters or end-of-input.
fn visit_image_attributes(html: &str, mut visit: impl FnMut(std::ops::Range<usize>, bool, bool)) {
    let bytes = html.as_bytes();
    let mut i = 0;
    let mut protected = Vec::<String>::new();
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let raw = protected
            .last()
            .filter(|tag| !matches!(tag.as_str(), "pre" | "code"));
        if let Some(tag) = raw {
            // Script and raw text may contain arbitrary '<', quotes and fake tags.
            if bytes.get(i + 1) != Some(&b'/')
                || !bytes
                    .get(i + 2..i + 2 + tag.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(tag.as_bytes()))
            {
                i += 1;
                continue;
            }
        } else if bytes[i..].starts_with(b"<!--") {
            let Some(end) = html[i + 4..].find("-->") else {
                break;
            };
            i += 4 + end + 3;
            continue;
        }
        i += 1;
        let closing = bytes.get(i) == Some(&b'/');
        if closing {
            i += 1;
        }
        if !bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'!' | b'?'))
        {
            continue;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'>' | b'/')
        {
            i += 1;
        }
        let tag = html[start..i].to_ascii_lowercase();
        if raw.is_some_and(|t| t != &tag) {
            continue;
        }
        let image = !closing && protected.is_empty() && matches!(tag.as_str(), "img" | "source");
        if closing {
            if protected.last() == Some(&tag) {
                protected.pop();
            }
        } else if matches!(
            tag.as_str(),
            "script" | "style" | "pre" | "code" | "textarea" | "title" | "noscript"
        ) {
            protected.push(tag);
        }
        while i < bytes.len() {
            i = skip_space(bytes, i);
            let Some(&b) = bytes.get(i) else { break };
            if b == b'>' {
                i += 1;
                break;
            }
            if matches!(b, b'/' | b'=') {
                i += 1;
                continue;
            }
            let key = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(bytes[i], b'=' | b'>' | b'/')
            {
                i += 1;
            }
            let name = html[key..i].to_ascii_lowercase();
            i = skip_space(bytes, i);
            if bytes.get(i) != Some(&b'=') {
                continue;
            }
            i = skip_space(bytes, i + 1);
            let quoted = matches!(bytes.get(i), Some(b'\'' | b'"'));
            let range = if let Some(&quote @ (b'\'' | b'"')) = bytes.get(i) {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i == bytes.len() {
                    break;
                }
                i += 1;
                start..i - 1
            } else {
                let start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                start..i
            };
            if image {
                if name == "src" || LAZY_IMAGE_ATTRS.contains(&name.as_str()) {
                    visit(range, false, quoted)
                } else if SRCSET_ATTRS.contains(&name.as_str()) {
                    visit(range, true, quoted)
                }
            }
        }
    }
}

pub(crate) fn preprocess_fulltext_html_inline_data_uris(
    raw_html: &str,
) -> Result<PreprocessedFullTextHtml, String> {
    let mut nonce = [0; 16];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let inline_prefix = format!("https://{KUU_INLINE_MEDIA_HOST}/{}/", hex::encode(nonce));
    let mut html = String::with_capacity(raw_html.len().min(MAX_FULLTEXT_HTML_BYTES));
    let mut inline_payloads = HashMap::new();
    let mut dedup = HashMap::<&str, String>::new();
    let mut remaining = MAX_TOTAL_INLINE_DECODED_BYTES;
    let mut copied = 0;

    let mut rewrite = |range: std::ops::Range<usize>, candidate_end: usize, quote_empty: bool| {
        let url = raw_html[range.clone()].trim_ascii();
        if !url
            .as_bytes()
            .get(..11)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"data:image/"))
        {
            return;
        }
        html.push_str(&raw_html[copied..range.start]);
        // Discard a rejected candidate's descriptor too, so "2x" cannot
        // accidentally become a relative image URL.
        copied = candidate_end;
        let before = html.len();
        if quote_empty {
            html.push_str("\"\"");
        }
        let Some((header, payload)) = url[11..].split_once(',') else {
            return;
        };
        let mut parts = header.split(';');
        if !matches!(
            parts
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "png" | "jpeg" | "jpg" | "gif" | "webp"
        ) || !parts.any(|p| p.trim().eq_ignore_ascii_case("base64"))
            || payload.is_empty()
        {
            return;
        }
        if let Some(placeholder) = dedup.get(payload) {
            copied = range.end;
            html.truncate(before);
            html.push_str(placeholder);
            return;
        }
        let symbols = payload.bytes().filter(|c| !c.is_ascii_whitespace());
        let pad = symbols.clone().rev().take_while(|&c| c == b'=').count();
        let estimate = (symbols.count().saturating_sub(pad) * 3) / 4;
        if pad > 2
            || estimate > MAX_IMAGE_BYTES.min(remaining)
            || inline_payloads.len() >= MAX_INLINE_DATA_IMAGES
        {
            return;
        }
        // 32 nonce digits + '/' + 38 digits = 'sha256/' + 64 hex digits.
        let placeholder = format!("{inline_prefix}{:038}", inline_payloads.len());
        copied = range.end;
        html.truncate(before);
        html.push_str(&placeholder);
        dedup.insert(payload, placeholder.clone());
        inline_payloads.insert(placeholder, payload.to_owned());
        remaining -= estimate;
    };
    visit_image_attributes(raw_html, |range, srcset, quoted| {
        if srcset {
            let base = range.start;
            visit_srcset(&raw_html[range], false, usize::MAX, |url, _, end| {
                rewrite(base + url.start..base + url.end, base + end, !quoted)
            });
        } else {
            let end = range.end;
            rewrite(range, end, !quoted);
        }
    });
    html.push_str(&raw_html[copied..]);
    if html.len() > MAX_FULLTEXT_HTML_BYTES {
        return Err(format!(
            "Full-text HTML exceeds {MAX_FULLTEXT_HTML_BYTES} byte budget"
        ));
    }
    Ok(PreprocessedFullTextHtml {
        html,
        inline_prefix,
        inline_payloads,
    })
}

fn decode_base64_bounded(input: &str, max_decoded_bytes: usize) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len().min(max_decoded_bytes.saturating_mul(4) / 3 + 4));
    let mut pad_count = 0usize;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad_count += 1;
            if pad_count > 2 {
                return Err("Invalid base64 padding".to_string());
            }
            continue;
        }
        if pad_count > 0 {
            return Err("Non-padding character after base64 padding".to_string());
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("Invalid base64 character".to_string()),
        };
        vals.push(v);
        // Check decoded byte upper bound early to fail fast on oversized payloads.
        let est = (vals.len() / 4) * 3;
        if est > max_decoded_bytes {
            return Err(format!(
                "Decoded base64 exceeds {max_decoded_bytes} byte limit"
            ));
        }
    }

    let total_symbols = vals.len() + pad_count;
    if total_symbols == 0
        || (pad_count > 0 && !total_symbols.is_multiple_of(4))
        || vals.len() % 4 == 1
    {
        return Err("Invalid base64 length".to_string());
    }

    let mut out = Vec::with_capacity(((vals.len() * 3) / 4).min(max_decoded_bytes));
    let mut idx = 0usize;
    while idx + 4 <= vals.len() {
        let a = vals[idx] as u32;
        let b = vals[idx + 1] as u32;
        let c = vals[idx + 2] as u32;
        let d = vals[idx + 3] as u32;
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        if out.len() + 3 > max_decoded_bytes {
            return Err(format!(
                "Decoded base64 exceeds {max_decoded_bytes} byte limit"
            ));
        }
        out.push(((triple >> 16) & 0xff) as u8);
        out.push(((triple >> 8) & 0xff) as u8);
        out.push((triple & 0xff) as u8);
        idx += 4;
    }

    let rem = vals.len() - idx;
    if rem == 2 {
        let a = vals[idx] as u32;
        let b = vals[idx + 1] as u32;
        if out.len() + 1 > max_decoded_bytes {
            return Err(format!(
                "Decoded base64 exceeds {max_decoded_bytes} byte limit"
            ));
        }
        out.push((((a << 2) | (b >> 4)) & 0xff) as u8);
    } else if rem == 3 {
        let a = vals[idx] as u32;
        let b = vals[idx + 1] as u32;
        let c = vals[idx + 2] as u32;
        if out.len() + 2 > max_decoded_bytes {
            return Err(format!(
                "Decoded base64 exceeds {max_decoded_bytes} byte limit"
            ));
        }
        out.push((((a << 2) | (b >> 4)) & 0xff) as u8);
        out.push((((b << 4) | (c >> 2)) & 0xff) as u8);
    }

    Ok(out)
}

// Grammar-independent, forward-only expansion. Only the per-extraction
// markers can authorize a download. Dropped cells, examples and malformed
// Markdown cannot grant, hide or reorder an image by mentioning its URL.
fn expand_image_slots(
    markdown: &str,
    slots: &ImageSlots,
    inline_prefix: &str,
    payloads: &HashMap<String, String>,
    budget: &mut InlineBudget,
) -> Result<MaterializedFullText, String> {
    if slots.prefix.is_empty() || markdown.len() > MAX_MARKDOWN_BYTES {
        return Err("Invalid full-text slot envelope".into());
    }
    let mut candidates = FullTextMedia::default();
    let mut seen = HashSet::<String>::new();
    let mut by_raw = HashMap::<[u8; 32], Option<String>>::new();
    let mut by_token = HashMap::<&str, Option<String>>::new();
    let mut remaining = MAX_TOTAL_INLINE_DECODED_BYTES;
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some((text, after)) = rest.split_once(&slots.prefix) {
        out.push_str(text);
        let n = after.bytes().take(5).take_while(u8::is_ascii_digit).count();
        if n == 0 || after.as_bytes().get(n) != Some(&b'Z') {
            return Err("Malformed image slot".into());
        }
        let id = after[..n]
            .parse::<usize>()
            .map_err(|_| "Invalid image slot ID")?;
        rest = &after[n + 1..];
        let slot = slots
            .entries
            .get(id)
            .filter(|s| s.slot_id == id)
            .ok_or("Unknown image slot")?;
        let url = slot.url.as_str();
        let alt = sanitize_md_alt(&slot.alt);
        // Reserve all remaining prose and markers. Admission must happen
        // before decoding or linking an asset. SHA and nonce URLs have equal length.
        let room = MAX_MARKDOWN_BYTES.saturating_sub(out.len() + rest.len());
        if slot.inline {
            const INLINE_TOKEN_OVERHEAD: usize = "![](<>)".len()
                + "https://".len()
                + "/sha256/".len()
                + KUU_INLINE_MEDIA_HOST.len()
                + 64;
            if !url.starts_with(inline_prefix) || alt.len() + INLINE_TOKEN_OVERHEAD > room {
                continue;
            }
            if !by_token.contains_key(url) && seen.len() >= MAX_IMAGES_PER_ARTICLE {
                continue;
            }
            let replacement = by_token.entry(url).or_insert_with(|| {
                let payload = payloads.get(url)?;
                let raw = decode_base64_bounded(payload, remaining.min(MAX_IMAGE_BYTES)).ok()?;
                remaining -= raw.len();
                let digest: [u8; 32] = Sha256::digest(&raw).into();
                by_raw
                    .entry(digest)
                    .or_insert_with(|| {
                        let image = prepare_inline_image(&raw, budget).ok()?;
                        let target = image.media.original_url.clone();
                        if seen.insert(target.clone()) {
                            candidates.ordered_urls.push(target.clone());
                            candidates.inline.push(image);
                        }
                        Some(target)
                    })
                    .clone()
            });
            if let Some(target) = replacement {
                out.push_str(&format_md_image(&alt, target));
            }
        } else if is_remote_image_candidate(url)
            && (seen.len() < MAX_IMAGES_PER_ARTICLE || seen.contains(url))
        {
            let image = format_md_image(&alt, url);
            if image.len() > room {
                continue;
            }
            out.push_str(&image);
            if seen.insert(url.to_owned()) {
                candidates.ordered_urls.push(url.to_owned());
                candidates.remote_urls.push(url.to_owned());
            }
        }
    }
    out.push_str(rest);
    if out.len() > MAX_MARKDOWN_BYTES || out.contains(&slots.prefix) || out.contains(inline_prefix)
    {
        return Err("Invalid final Markdown or unresolved image marker".into());
    }
    Ok(MaterializedFullText {
        markdown: out,
        candidates,
    })
}

pub(crate) async fn finalize_fulltext(
    converted: ConvertedMarkdown,
    prefix: String,
    payloads: HashMap<String, String>,
) -> Result<MaterializedFullText, String> {
    run_media_cpu(move || {
        expand_image_slots(
            &converted.markdown,
            &converted.slots,
            &prefix,
            &payloads,
            &mut InlineBudget::default(),
        )
    })
    .await
}

/// Extracts the primary article body from a full HTML page (<= 4 MiB) and converts it to
/// Markdown + image URLs using the same bounded DOM converter.
pub fn extract_main_html_and_convert(
    raw_html: &str,
    page_url_str: &str,
) -> Result<ConvertedMarkdown, String> {
    if raw_html.len() > MAX_FULLTEXT_HTML_BYTES {
        return Err(format!(
            "Full-text HTML exceeds {} byte budget",
            MAX_FULLTEXT_HTML_BYTES
        ));
    }

    let base_url = Url::parse(page_url_str).ok();
    let doc = Html::parse_document(raw_html);

    let best_node = select_best_article_container(&doc);
    let fell_back_to_body = best_node.is_none();
    let mut conv = MarkdownConverter::new(base_url.as_ref(), true, MAX_MARKDOWN_BYTES);
    let mut extracted_root_ref: Option<ElementRef<'_>> = None;
    if let Some(el_ref) = best_node {
        extracted_root_ref = Some(el_ref);
        conv.walk_node(*el_ref, 0);
    } else if let Ok(body_sel) = Selector::parse("body") {
        if let Some(body) = doc.select(&body_sel).next() {
            extracted_root_ref = Some(body);
            conv.walk_node(*body, 0);
        } else {
            conv.walk_node(doc.tree.root(), 0);
        }
    }

    let markdown = normalize_markdown_whitespace(&conv.out, MAX_MARKDOWN_BYTES);

    // P1-1 & P1-5: O(n) linear visible-text check + non-link prose quality gate.
    // Rejects pure link directories (e.g. <ul><li><a> long titles) and nav/footer dumps
    // while allowing clean simple <body> essays through.
    let visible_chars = crate::db::strip_markdown_to_visible_text(&markdown)
        .chars()
        .count();
    if fell_back_to_body && visible_chars < 40 {
        return Err("Fallback body extraction yielded insufficient visible text".to_string());
    }
    if let Some(root_el) = extracted_root_ref {
        if is_low_quality_extracted_dump(root_el, fell_back_to_body) {
            return Err("Extracted HTML rejected as link/navigation dump".to_string());
        }
    }

    // Only actual body images can authorize a full-text download. Do not
    // synthesize an image from page metadata when the article is text-only.
    Ok(ConvertedMarkdown {
        markdown,
        image_urls: conv.image_urls,
        slots: conv.slots,
    })
}

#[derive(Default)]
struct DomTextMetrics {
    total_chars: usize,
    link_chars: usize,
    non_link_prose_chars: usize,
    has_chrome: bool,
}

/// Single-pass linear DOM text metrics separating link text from non-link prose without
/// double-counting nested blocks (P1-1).
fn measure_dom_text_metrics(root: ElementRef<'_>) -> (usize, usize, usize, bool) {
    fn walk(
        node: NodeRef<'_, Node>,
        depth: usize,
        in_link: bool,
        in_prose: bool,
        metrics: &mut DomTextMetrics,
    ) {
        if depth > MAX_DOM_DEPTH {
            return;
        }
        match node.value() {
            Node::Text(t) => {
                let len = t.text.chars().filter(|c| !c.is_whitespace()).count();
                if len == 0 {
                    return;
                }
                metrics.total_chars = metrics.total_chars.saturating_add(len);
                if in_link {
                    metrics.link_chars = metrics.link_chars.saturating_add(len);
                } else if in_prose {
                    metrics.non_link_prose_chars = metrics.non_link_prose_chars.saturating_add(len);
                }
            }
            Node::Element(el) => {
                let tag = el.name().to_ascii_lowercase();
                if is_ignored_non_content_tag(&tag) {
                    return;
                }
                if matches!(tag.as_str(), "nav" | "header" | "footer" | "aside") {
                    metrics.has_chrome = true;
                    // P1-1: MarkdownConverter strips chrome subtrees, so never count their text as prose!
                    return;
                }
                if is_boilerplate_element(el, &tag) {
                    // P1-1: Reuse exact same boilerplate exclusion as MarkdownConverter.
                    return;
                }
                let next_in_link = in_link || tag == "a";
                let next_in_prose = in_prose
                    || matches!(
                        tag.as_str(),
                        "p" | "blockquote" | "pre" | "li" | "dd" | "figcaption"
                    );
                for child in node.children() {
                    walk(child, depth + 1, next_in_link, next_in_prose, metrics);
                }
            }
            _ => {
                for child in node.children() {
                    walk(child, depth + 1, in_link, in_prose, metrics);
                }
            }
        }
    }

    let mut metrics = DomTextMetrics::default();
    walk(*root, 0, false, false, &mut metrics);
    (
        metrics.total_chars,
        metrics.link_chars,
        metrics.non_link_prose_chars,
        metrics.has_chrome,
    )
}

fn is_low_quality_extracted_dump(root: ElementRef<'_>, fell_back_to_body: bool) -> bool {
    let (total_chars, link_chars, non_link_prose_chars, has_chrome) =
        measure_dom_text_metrics(root);
    if total_chars == 0 {
        return true;
    }

    // P1-1: Reject pure link-directory pages (e.g. 12x 25-char <ul><li><a> items)
    if non_link_prose_chars < 40 && link_chars * 10 > total_chars * 5 {
        return true;
    }
    if fell_back_to_body {
        if has_chrome && non_link_prose_chars < 160 {
            return true;
        }
        if total_chars >= 180 && link_chars * 100 > total_chars * 65 && non_link_prose_chars < 160 {
            return true;
        }
    } else if total_chars >= 240
        && link_chars * 100 > total_chars * 78
        && non_link_prose_chars < 100
    {
        return true;
    }
    false
}

fn select_best_article_container<'a>(doc: &'a Html) -> Option<ElementRef<'a>> {
    let body_selectors = [
        "#js_content",
        ".rich_media_content",
        ".post-content",
        ".article-content",
        ".entry-content",
        ".markdown-body",
        ".prose",
        ".post-body",
        ".article-body",
    ];
    let article_selectors = ["article"];
    let wrapper_selectors = ["main", "[role='main']"];

    let p_sel = Selector::parse("p").ok()?;

    let has_excluded_self_or_ancestor = |node: ElementRef<'a>| -> bool {
        let mut cur = Some(node);
        while let Some(el) = cur {
            let tag = el.value().name().to_ascii_lowercase();
            if is_ignored_non_content_tag(&tag) || is_boilerplate_element(el.value(), &tag) {
                return true;
            }
            cur = el.parent().and_then(ElementRef::wrap);
        }
        false
    };

    let has_boilerplate_ancestor = |node: ElementRef<'a>, stop_at: ElementRef<'a>| -> bool {
        let mut cur = Some(node);
        while let Some(el) = cur {
            let tag = el.value().name().to_ascii_lowercase();
            if is_ignored_non_content_tag(&tag) || is_boilerplate_element(el.value(), &tag) {
                return true;
            }
            if el.id() == stop_at.id() {
                break;
            }
            cur = el.parent().and_then(ElementRef::wrap);
        }
        false
    };

    let score_element = |el: ElementRef<'a>| -> (usize, usize) {
        // P1-1: Reject any candidate that is itself OR lives inside a boilerplate/non-content
        // ancestor (e.g. `<footer><div><p>disclaimer</p></div></footer>`).
        if has_excluded_self_or_ancestor(el) {
            return (0, 0);
        }
        // P2-1(R4): Compute total_len and link_len using the exact same single-pass exclusion walk
        // so excluded descendant subtrees (`<footer>`, `<form>`, `<script>`, boilerplate) never
        // inflate an empty wrapper's score above a sibling real article container.
        let (total_len, link_len, _, _) = measure_dom_text_metrics(el);
        if total_len == 0 {
            return (0, 0);
        }
        let mut p_text_len = 0usize;
        for p in el.select(&p_sel) {
            if has_boilerplate_ancestor(p, el) {
                continue;
            }
            // P2-1(R5): Exclude boilerplate/non-content descendants INSIDE `<p>` too
            // (e.g. `<span class="comments">` inside a paragraph).
            let (len, _, _, _) = measure_dom_text_metrics(p);
            if len >= 20 {
                p_text_len += len;
            }
        }

        let base_score = if p_text_len > 0 {
            p_text_len * 2 + total_len / 4
        } else {
            total_len / 2
        };
        let final_score = if total_len > 0 && link_len * 10 > total_len * 6 {
            base_score / 4
        } else {
            base_score
        };
        (final_score, p_text_len)
    };

    let pick_best_from = |selectors: &[&str]| -> Option<(usize, usize, ElementRef<'a>)> {
        let mut best: Option<(usize, usize, ElementRef<'a>)> = None;
        for sel_str in selectors {
            if let Ok(sel) = Selector::parse(sel_str) {
                for el in doc.select(&sel) {
                    let (s, p_len) = score_element(el);
                    if s >= 120 && best.as_ref().map(|(bs, _, _)| s > *bs).unwrap_or(true) {
                        best = Some((s, p_len, el));
                    }
                }
            }
        }
        best
    };

    let best_body = pick_best_from(&body_selectors);
    let best_article = pick_best_from(&article_selectors);
    let best_wrapper = pick_best_from(&wrapper_selectors);

    let max_outer_p = best_article
        .as_ref()
        .map(|(_, p, _)| *p)
        .unwrap_or(0)
        .max(best_wrapper.as_ref().map(|(_, p, _)| *p).unwrap_or(0));

    // Prefer a specific article-body container (e.g. `.post-content`) over outer `<article>` / `<main>`
    // whenever it captures >= 80% of the outer paragraph text, avoiding breadcrumbs/TOC/prev-next noise.
    if let Some((_, body_p, body_el)) = best_body {
        if max_outer_p == 0 || body_p.saturating_mul(10) >= max_outer_p.saturating_mul(8) {
            return Some(body_el);
        }
    }
    if let Some((_, art_p, art_el)) = best_article {
        let wrapper_p = best_wrapper.as_ref().map(|(_, p, _)| *p).unwrap_or(0);
        if wrapper_p == 0 || art_p.saturating_mul(10) >= wrapper_p.saturating_mul(8) {
            return Some(art_el);
        }
    }
    if let Some((_, _, best_semantic)) = [best_body, best_article, best_wrapper]
        .into_iter()
        .flatten()
        .max_by_key(|(s, _, _)| *s)
    {
        return Some(best_semantic);
    }

    let mut best_fallback: Option<(usize, ElementRef<'a>)> = None;
    if let Ok(div_sel) = Selector::parse("div, section") {
        for el in doc.select(&div_sel) {
            let tag = el.value().name().to_ascii_lowercase();
            if is_boilerplate_element(el.value(), &tag) {
                continue;
            }
            let (s, _) = score_element(el);
            if s >= 160
                && best_fallback
                    .as_ref()
                    .map(|(bs, _)| s > *bs)
                    .unwrap_or(true)
            {
                best_fallback = Some((s, el));
            }
        }
    }
    best_fallback.map(|(_, el)| el)
}

/// Parses OPML 1.0/2.0 XML after running the streaming security pre-scan, preserving nested
/// folder names (truncated <= 128 chars) and enforcing the 2 MiB / 500 feed caps.
/// P2-2: Rejects raw attribute byte lengths > MAX_URL_BYTES BEFORE any UTF-8 truncation.
pub fn parse_opml_outlines(xml_content: &str) -> Result<Vec<OpmlFeedOutline>, String> {
    if xml_content.len() > MAX_OPML_BYTES {
        return Err("OPML 文件超过 2 MiB 限制".to_string());
    }
    prescan_xml_security(xml_content)?;

    let mut reader = Reader::from_str(xml_content);
    reader.config_mut().check_end_names = false;

    let mut outlines = Vec::new();
    let mut folder_stack: Vec<Option<String>> = Vec::new();

    let extract_outline =
        |e: &BytesStart<'_>| -> (Option<(String, bool)>, String, Option<String>, String) {
            let mut xml_url: Option<(String, bool)> = None;
            let mut html_url: Option<String> = None;
            let mut title: Option<String> = None;
            let mut text: Option<String> = None;
            let mut description = String::new();

            for attr in e.attributes().flatten() {
                let key: &str = attr.key.as_ref();
                let val = attr
                    .normalized_value(XmlVersion::Implicit1_0)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| attr.value.to_string());
                let trimmed = val.trim();
                if key.eq_ignore_ascii_case("xmlurl") {
                    if !trimmed.is_empty() {
                        if trimmed.len() > MAX_URL_BYTES {
                            xml_url =
                                Some((sanitize_url_for_log(slice_utf8_prefix(trimmed, 200)), true));
                        } else {
                            xml_url = Some((trimmed.to_string(), false));
                        }
                    }
                } else if key.eq_ignore_ascii_case("htmlurl") {
                    if !trimmed.is_empty() && trimmed.len() <= MAX_URL_BYTES {
                        html_url = Some(trimmed.to_string());
                    }
                } else if key.eq_ignore_ascii_case("title") {
                    if !trimmed.is_empty() {
                        title = Some(truncate_chars(trimmed, MAX_FEED_TITLE_CHARS));
                    }
                } else if key.eq_ignore_ascii_case("text") {
                    if !trimmed.is_empty() {
                        text = Some(truncate_chars(trimmed, MAX_FEED_TITLE_CHARS));
                    }
                } else if key.eq_ignore_ascii_case("description") {
                    description = truncate_chars(trimmed, MAX_FEED_DESCRIPTION_CHARS);
                }
            }

            let display_name = title.or(text).unwrap_or_default();
            (xml_url, display_name, html_url, description)
        };

    let current_folder = |stack: &[Option<String>]| -> String {
        let joined = stack
            .iter()
            .filter_map(|opt| opt.as_deref())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" / ");
        truncate_chars(&joined, MAX_OPML_FOLDER_CHARS)
    };

    loop {
        match reader
            .read_event()
            .map_err(|e| format!("Invalid OPML XML: {e}"))?
        {
            Event::Start(e) => {
                let local = e.local_name();
                if local.as_ref().eq_ignore_ascii_case("outline") {
                    let (xml_url, name, html_url, description) = extract_outline(&e);
                    if let Some((url, exceeded)) = xml_url {
                        if outlines.len() >= MAX_OPML_FEEDS {
                            return Err(format!("OPML 订阅源数量超过 {MAX_OPML_FEEDS} 个上限"));
                        }
                        let folder = current_folder(&folder_stack);
                        outlines.push(OpmlFeedOutline {
                            url,
                            url_exceeded_limit: exceeded,
                            title: name,
                            site_url: html_url,
                            description,
                            folder,
                        });
                        folder_stack.push(None);
                    } else {
                        let bounded_folder = truncate_chars(&name, MAX_OPML_FOLDER_CHARS);
                        folder_stack.push(if bounded_folder.is_empty() {
                            None
                        } else {
                            Some(bounded_folder)
                        });
                    }
                }
            }
            Event::Empty(e) => {
                let local = e.local_name();
                if local.as_ref().eq_ignore_ascii_case("outline") {
                    let (xml_url, name, html_url, description) = extract_outline(&e);
                    if let Some((url, exceeded)) = xml_url {
                        if outlines.len() >= MAX_OPML_FEEDS {
                            return Err(format!("OPML 订阅源数量超过 {MAX_OPML_FEEDS} 个上限"));
                        }
                        let folder = current_folder(&folder_stack);
                        outlines.push(OpmlFeedOutline {
                            url,
                            url_exceeded_limit: exceeded,
                            title: name,
                            site_url: html_url,
                            description,
                            folder,
                        });
                    }
                }
            }
            Event::End(e) => {
                let local = e.local_name();
                if local.as_ref().eq_ignore_ascii_case("outline") {
                    folder_stack.pop();
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok(outlines)
}

fn escape_xml_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        // Strip XML 1.0 illegal control characters
        if ch < '\u{20}' && !matches!(ch, '\t' | '\n' | '\r') {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn export_opml_xml(feeds: &[FeedItem]) -> String {
    let mut root_feeds: Vec<&FeedItem> = Vec::new();
    let mut grouped: BTreeMap<String, Vec<&FeedItem>> = BTreeMap::new();

    for feed in feeds {
        let folder = feed.folder.trim();
        if folder.is_empty() {
            root_feeds.push(feed);
        } else {
            grouped.entry(folder.to_string()).or_default().push(feed);
        }
    }

    let now_rfc2822 = Utc::now().to_rfc2822();
    let mut xml = String::with_capacity(1024 + feeds.len() * 180);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<opml version=\"2.0\">\n");
    xml.push_str("  <head>\n");
    xml.push_str("    <title>Kuu Subscriptions</title>\n");
    xml.push_str(&format!(
        "    <dateCreated>{}</dateCreated>\n",
        escape_xml_attr(&now_rfc2822)
    ));
    xml.push_str("  </head>\n");
    xml.push_str("  <body>\n");

    let write_feed_outline = |buf: &mut String, indent: &str, f: &FeedItem| {
        buf.push_str(indent);
        buf.push_str("<outline type=\"rss\" text=\"");
        buf.push_str(&escape_xml_attr(&f.title));
        buf.push_str("\" title=\"");
        buf.push_str(&escape_xml_attr(&f.title));
        buf.push_str("\" xmlUrl=\"");
        buf.push_str(&escape_xml_attr(&f.url));
        buf.push('"');
        if let Some(ref site) = f.site_url {
            if !site.trim().is_empty() {
                buf.push_str(" htmlUrl=\"");
                buf.push_str(&escape_xml_attr(site));
                buf.push('"');
            }
        }
        if !f.description.trim().is_empty() {
            buf.push_str(" description=\"");
            buf.push_str(&escape_xml_attr(&f.description));
            buf.push('"');
        }
        buf.push_str(" />\n");
    };

    for f in root_feeds {
        write_feed_outline(&mut xml, "    ", f);
    }

    for (folder, list) in grouped {
        let escaped_folder = escape_xml_attr(&folder);
        xml.push_str(&format!(
            "    <outline text=\"{escaped_folder}\" title=\"{escaped_folder}\">\n"
        ));
        for f in list {
            write_feed_outline(&mut xml, "      ", f);
        }
        xml.push_str("    </outline>\n");
    }

    xml.push_str("  </body>\n");
    xml.push_str("</opml>\n");
    xml
}

#[cfg(test)]
pub(crate) fn simple_base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() {
            data[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < data.len() {
            data[i + 2] as u32
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if i + 1 < data.len() {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if i + 2 < data.len() {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
        i += 3;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::UpdateFeedPatch;
    use axum::http::{HeaderMap as AxumHeaders, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[test]
    fn xml_prescan_rejects_doctype_entity_and_deep_nesting() {
        let xxe = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE foo [
  <!ENTITY xxe SYSTEM "file:///etc/passwd">
]>
<rss version="2.0"><channel><title>&xxe;</title></channel></rss>"#;
        let err = prescan_xml_security(xxe).unwrap_err();
        assert!(err.contains("DOCTYPE") || err.contains("DTD"));

        let billion_laughs = r#"<?xml version="1.0"?>
<!DOCTYPE lolz [
  <!ENTITY lol "lol">
  <!ENTITY lol2 "&lol;&lol;&lol;&lol;">
]>
<opml version="2.0"><body>&lol2;</body></opml>"#;
        assert!(prescan_xml_security(billion_laughs).is_err());

        // Standalone <!ENTITY outside DOCTYPE is also rejected
        let bare_entity = r#"<?xml version="1.0"?><!ENTITY x "y"><rss></rss>"#;
        assert!(prescan_xml_security(bare_entity).is_err());

        // Deep nesting > 64 is rejected
        let mut deep = String::new();
        for _ in 0..70 {
            deep.push_str("<a>");
        }
        for _ in 0..70 {
            deep.push_str("</a>");
        }
        let deep_err = prescan_xml_security(&deep).unwrap_err();
        assert!(deep_err.contains("depth"));

        // Valid UTF-16LE XML with BOM decodes cleanly and passes prescan
        let utf8_xml = "<?xml version=\"1.0\" encoding=\"UTF-16\"?><rss><channel><item><title>禅意</title></item></channel></rss>";
        let mut utf16_bytes = vec![0xFF, 0xFE];
        for unit in utf8_xml.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let decoded = decode_xml_bytes_to_utf8(&utf16_bytes).unwrap();
        assert!(decoded.contains("encoding=\"UTF-8\""));
        let stats = prescan_xml_security(&decoded).unwrap();
        assert_eq!(stats.item_count, 1);
    }

    #[test]
    fn html_to_markdown_handles_lazy_images_parens_cover_code_table_headings_and_url_caps() {
        let base = Url::parse("https://blog.example.com/posts/2026/zen-reader").unwrap();
        let long_url = format!("https://evil.example.com/{}", "x".repeat(2100));
        let html = format!(
            r#"
            <h1>主标题</h1>
            <h5>五级标题</h5>
            <h6>六级标题</h6>
            <p>第一段含 <strong>粗体</strong>、<em>斜体</em>、<del>删除</del>、<code>inline()</code> 与
               <a href="/about">相对链接</a> 和
               <a href="javascript:alert(1)">危险链接</a> 和
               <a href="{long_url}">超长链接</a>。</p>
            <img data-src="/images/lazy-hero(1).png" src="data:image/gif;base64,R0lGODlhAQABAIAAAP==" alt="懒加载图" />
            <img src="https://tracker.example.com/pixel.gif" width="1" height="1" alt="pixel" />
            <img srcset="https://cdn.example.com/s.jpg 400w, https://cdn.example.com/l.jpg 1200w" alt="高清图" />
            <pre><code class="language-rust">fn main() {{ println!("hi"); }}</code></pre>
            <table>
              <thead><tr><th>特性</th><th>说明</th></tr></thead>
              <tbody><tr><td>本地优先</td><td>SQLite WAL</td></tr></tbody>
            </table>
            <script>alert('xss')</script>
            "#
        );

        let converted = html_to_markdown_with_images(
            &html,
            Some(&base),
            MAX_RSS_ENTRY_HTML_BYTES,
            Some("https://cdn.example.com/cover.jpg"),
        )
        .unwrap();

        // Cover image prepended with angle-bracket CommonMark syntax
        assert!(converted
            .markdown
            .starts_with("![](<https://cdn.example.com/cover.jpg>)"));
        // Parentheses URL preserved unencoded inside angle-bracket syntax matching image_urls 100%!
        assert!(converted
            .markdown
            .contains("![懒加载图](<https://blog.example.com/images/lazy-hero(1).png>)"));
        // h5 and h6 downgraded to #### for markdownRenderer.ts
        assert!(converted.markdown.contains("#### 五级标题"));
        assert!(converted.markdown.contains("#### 六级标题"));
        // Relative link resolved; javascript: and >2048 links stripped to plain text
        assert!(converted
            .markdown
            .contains("[相对链接](https://blog.example.com/about)"));
        assert!(!converted.markdown.contains("javascript:alert"));
        assert!(converted.markdown.contains("危险链接"));
        assert!(!converted.markdown.contains(&long_url));
        assert!(converted.markdown.contains("超长链接"));
        // Code block with language-rust & GFM table preserved
        assert!(converted.markdown.contains("```rust\nfn main()"));
        assert!(converted
            .markdown
            .contains("| 特性 | 说明 |\n| --- | --- |\n| 本地优先 | SQLite WAL |"));
        // Script and 1x1 tracking pixel stripped
        assert!(!converted.markdown.contains("alert('xss')"));
        assert!(!converted.markdown.contains("pixel.gif"));
        // Image URLs collected in order: cover, lazy data-src with parens, srcset 1200w
        assert_eq!(
            converted.image_urls,
            vec![
                "https://cdn.example.com/cover.jpg".to_string(),
                "https://blog.example.com/images/lazy-hero(1).png".to_string(),
                "https://cdn.example.com/l.jpg".to_string(),
            ]
        );
    }

    #[test]
    fn enforces_50_entry_cap_truncates_giant_feed_title_bounds_tables_and_hashes_long_guids() {
        // 1. Feed with 80 items + giant 40,000-char title + two 600-byte same-prefix GUIDs
        let giant_title = "禅".repeat(40_000);
        let shared_guid_prefix = "https://example.com/very/long/guid/".to_string() + &"a".repeat(550);
        let mut items_xml = String::new();
        for i in 0..80 {
            let guid = if i == 0 {
                format!("{shared_guid_prefix}-suffix-001")
            } else if i == 1 {
                format!("{shared_guid_prefix}-suffix-002")
            } else {
                format!("guid-{i:03}")
            };
            items_xml.push_str(&format!(
                "<item><guid>{guid}</guid><title>条目 {i}</title><link>https://cap.example.com/p/{i}</link><description>正文 {i}</description></item>"
            ));
        }
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>{giant_title}</title><link>https://cap.example.com</link>{items_xml}</channel></rss>"
        );

        let bundle = parse_feed_bytes_safely(
            xml.as_bytes(),
            "https://cap.example.com/rss.xml",
            Some("application/rss+xml"),
        )
        .unwrap();

        // Strictly capped at 50 entries even though XML has 80 (< MAX_XML_ITEMS = 2000)
        assert_eq!(bundle.entries.len(), MAX_ENTRIES_PER_REFRESH);
        // Feed title & copied site_name bounded <= 256 chars (no 40,000 * 50 amplification!)
        assert_eq!(bundle.title.chars().count(), MAX_FEED_TITLE_CHARS);
        assert_eq!(
            bundle.entries[0]
                .site_name
                .as_deref()
                .unwrap()
                .chars()
                .count(),
            MAX_FEED_TITLE_CHARS
        );
        // Two 600-byte GUIDs with identical 550-byte prefix MUST produce distinct sha256 hashes!
        assert!(bundle.entries[0].guid.starts_with("sha256:"));
        assert!(bundle.entries[1].guid.starts_with("sha256:"));
        assert_ne!(bundle.entries[0].guid, bundle.entries[1].guid);

        // 2. Oversized HTML table (> 2,500 cells) stays strictly bounded by MAX_TABLE_CELLS (2000)
        let mut table_html = String::from("<table><tbody>");
        for r in 0..650 {
            table_html.push_str(&format!(
                "<tr><td>r{r}c0</td><td>r{r}c1</td><td>r{r}c2</td><td>r{r}c3</td></tr>"
            ));
        }
        table_html.push_str("</tbody></table>");
        let conv =
            html_to_markdown_with_images(&table_html, None, MAX_RSS_ENTRY_HTML_BYTES, None)
                .unwrap();
        // 2000 cells / 4 cols = 500 data rows (+ 1 separator row = 501 lines)
        let lines_count = conv.markdown.lines().count();
        assert!(
            lines_count <= 505,
            "Table output should be capped at ~500 rows (MAX_TABLE_CELLS=2000), got {lines_count}"
        );
    }

    #[test]
    fn feed_url_preserves_query_order_and_redacts_logs() {
        let raw = "https://rsshub.example.com/feed/?b=2&a=1&token=secret123";
        let kept = validate_feed_url(raw).unwrap();
        assert_eq!(kept, raw);

        let canon =
            canonicalize_feed_url("HTTPS://RSSHub.Example.COM:443/feed/?b=2&a=1#frag").unwrap();
        assert_eq!(canon, "https://rsshub.example.com/feed/?b=2&a=1");

        let logged = sanitize_url_for_log(raw);
        assert!(!logged.contains("secret123"));
        assert_eq!(logged, "https://rsshub.example.com/feed/?[redacted]");
    }

    #[test]
    fn backoff_formula_caps_cleanly_without_overflow() {
        assert_eq!(compute_backoff_minutes(30, 0), 30);
        assert_eq!(compute_backoff_minutes(30, 1), 60);
        assert_eq!(compute_backoff_minutes(30, 2), 120);
        assert_eq!(compute_backoff_minutes(30, 4), 360);
        assert_eq!(compute_backoff_minutes(30, 50), 360);
        assert_eq!(compute_backoff_minutes(720, 3), 720);
        assert_eq!(compute_backoff_minutes(1, 0), 5); // clamped min
    }

    #[test]
    fn opml_export_escapes_xml_and_roundtrips_cleanly() {
        let now = Utc::now().timestamp_millis();
        let feeds = vec![
            FeedItem {
                id: "f1".into(),
                url: "https://example.com/rss.xml?a=1&b=2".into(),
                site_url: Some("https://example.com".into()),
                title: "Rust & \"Zen\" <Reader>".into(),
                description: "Notes & 'Thoughts'".into(),
                folder: "技术 & 架构".into(),
                fetch_interval_min: 30,
                fetch_full_text: false,
                enabled: true,
                last_fetched_at: None,
                last_success_at: None,
                last_error: None,
                consecutive_errors: 0,
                article_count: 0,
                created_at: now,
                updated_at: now,
            },
            FeedItem {
                id: "f2".into(),
                url: "https://blog.example.org/atom.xml".into(),
                site_url: None,
                title: "独立博客".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 60,
                fetch_full_text: true,
                enabled: true,
                last_fetched_at: None,
                last_success_at: None,
                last_error: None,
                consecutive_errors: 0,
                article_count: 0,
                created_at: now,
                updated_at: now,
            },
        ];

        let exported = export_opml_xml(&feeds);
        assert!(exported.contains("&amp;"));
        assert!(exported.contains("&lt;Reader&gt;"));
        assert!(exported.contains("&quot;Zen&quot;"));

        let parsed = parse_opml_outlines(&exported).unwrap();
        assert_eq!(parsed.len(), 2);

        let f1 = parsed
            .iter()
            .find(|o| o.url == "https://example.com/rss.xml?a=1&b=2")
            .unwrap();
        assert_eq!(f1.title, "Rust & \"Zen\" <Reader>");
        assert_eq!(f1.folder, "技术 & 架构");
        assert_eq!(f1.description, "Notes & 'Thoughts'");

        let f2 = parsed
            .iter()
            .find(|o| o.url == "https://blog.example.org/atom.xml")
            .unwrap();
        assert_eq!(f2.title, "独立博客");
        assert_eq!(f2.folder, "");
    }

    #[test]
    fn raii_set_lock_guard_prevents_concurrent_lock_and_releases_on_drop() {
        let set = Arc::new(Mutex::new(HashSet::new()));
        {
            let guard1 = SetLockGuard::try_acquire(set.clone(), "feed-1".to_string());
            assert!(guard1.is_some());
            let guard2 = SetLockGuard::try_acquire(set.clone(), "feed-1".to_string());
            assert!(guard2.is_none());
            let guard_other = SetLockGuard::try_acquire(set.clone(), "feed-2".to_string());
            assert!(guard_other.is_some());
        }
        let guard3 = SetLockGuard::try_acquire(set.clone(), "feed-1".to_string());
        assert!(guard3.is_some());
    }

    #[test]
    fn discovers_rss_atom_and_json_feed_links_from_html() {
        let html = r#"
        <!doctype html>
        <html>
          <head>
            <link rel="stylesheet" href="/style.css" />
            <link rel="alternate" type="application/rss+xml; charset=utf-8" href="/feed.xml" />
            <link rel="alternate" type="application/atom+xml" href="https://blog.example.com/atom.xml" />
            <link rel="alternate" type="application/feed+json" href="/feed.json" />
            <link rel="alternate" type="application/rss+xml" href="http://127.0.0.1/evil.xml" />
          </head>
          <body>Hello</body>
        </html>
        "#;
        let found = discover_feed_links_from_html(html, "https://blog.example.com/posts/1").unwrap();
        assert_eq!(
            found,
            vec![
                "https://blog.example.com/feed.xml".to_string(),
                "https://blog.example.com/atom.xml".to_string(),
                "https://blog.example.com/feed.json".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn opml_import_handles_duplicates_invalid_urls_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let mq = MediaCacheQueue::new(db.clone(), None);
        let svc = RssService::new(db.clone(), mq, None);

        let opml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <opml version="2.0">
          <body>
            <outline text="工程" title="工程">
              <outline type="rss" text="Feed A" xmlUrl="https://example.com/a.xml" htmlUrl="https://example.com" />
              <outline type="rss" text="Feed A Dup" xmlUrl="HTTPS://Example.COM:443/a.xml#top" />
              <outline type="rss" text="Bad Local" xmlUrl="http://127.0.0.1/private.xml" />
            </outline>
            <outline type="rss" text="Feed B" xmlUrl="https://example.org/b.xml" />
          </body>
        </opml>"#;

        let res = svc.import_opml(opml.to_string()).await.unwrap();
        assert_eq!(res.imported_count, 2);
        assert_eq!(res.skipped_duplicate_count, 1);
        assert_eq!(res.invalid_count, 1);
        assert_eq!(res.errors.len(), 1);

        let feeds = db.list_feeds().await.unwrap();
        assert_eq!(feeds.len(), 2);
        let feed_a = feeds
            .iter()
            .find(|f| f.url == "https://example.com/a.xml")
            .unwrap();
        assert_eq!(feed_a.folder, "工程");

        let res2 = svc.import_opml(opml.to_string()).await.unwrap();
        assert_eq!(res2.imported_count, 0);
        assert_eq!(res2.skipped_duplicate_count, 3);
        assert_eq!(res2.invalid_count, 1);
    }

    #[test]
    fn parses_rss2_with_media_cover_and_enclosure_cleanly() {
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/">
          <channel>
            <title>禅意技术周刊</title>
            <link>https://weekly.example.com</link>
            <description>本地优先架构与阅读器设计</description>
            <item>
              <guid>post-001</guid>
              <title>SQLite WAL 实践</title>
              <link>https://weekly.example.com/posts/wal</link>
              <pubDate>Sat, 26 Dec 2026 10:00:00 GMT</pubDate>
              <enclosure url="https://cdn.example.com/cover-wal.jpg" length="12345" type="image/jpeg" />
              <description><![CDATA[<p>单写队列搭配只读连接池，支持并发阅读。</p><img data-src="/img/wal.png" alt="架构图" />]]></description>
            </item>
          </channel>
        </rss>"#;

        let bundle = parse_feed_bytes_safely(
            rss_xml.as_bytes(),
            "https://weekly.example.com/rss.xml",
            Some("application/rss+xml"),
        )
        .unwrap();
        assert_eq!(bundle.title, "禅意技术周刊");
        assert_eq!(bundle.site_url.as_deref(), Some("https://weekly.example.com/"));
        assert_eq!(bundle.entries.len(), 1);

        let entry = &bundle.entries[0];
        assert_eq!(entry.guid, "post-001");
        assert!(entry
            .content_markdown
            .starts_with("![](<https://cdn.example.com/cover-wal.jpg>)"));
        assert!(entry
            .image_urls
            .contains(&"https://cdn.example.com/cover-wal.jpg".to_string()));
        assert!(entry
            .image_urls
            .contains(&"https://weekly.example.com/img/wal.png".to_string()));
    }

    #[tokio::test]
    async fn auto_fulltext_enqueues_only_final_revision_2_images_and_304_backfills_missing_media() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        // Build a local HTTP server with:
        // - `/feed.xml`: 5 RSS entries, each with 22 summary images (= 110 summary images) + links to `/post/{i}`
        // - `/post/{i}`: full-text HTML page with 20 new images (= 100 final rev-2 images) + rich prose!
        // Also supports conditional GET returning HTTP 304 Not Modified on `"etag-budget-v1"`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_origin = format!("http://{addr}");

        let feed_origin = base_origin.clone();
        let post_origin = base_origin.clone();
        let app = Router::new()
            .route(
                "/feed.xml",
                get(move |headers: AxumHeaders| {
                    let origin = feed_origin.clone();
                    async move {
                        if headers
                            .get("if-none-match")
                            .and_then(|v| v.to_str().ok())
                            == Some("\"etag-budget-v1\"")
                        {
                            return (StatusCode::NOT_MODIFIED, [("etag", "\"etag-budget-v1\"")])
                                .into_response();
                        }
                        let mut items = String::new();
                        for i in 0..5 {
                            let mut imgs = String::new();
                            for j in 0..22 {
                                imgs.push_str(&format!(
                                    "<img src=\"https://img.example.com/rss-{i}-{j}.jpg\" />"
                                ));
                            }
                            items.push_str(&format!(
                                "<item><guid>budget-{i}</guid><title>文章 {i}</title><link>{origin}/post/{i}</link><description><![CDATA[<p>短摘要 {i}</p>{imgs}]]></description></item>"
                            ));
                        }
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Budget Feed</title><link>{origin}</link>{items}</channel></rss>"
                        );
                        (
                            StatusCode::OK,
                            [
                                ("content-type", "application/rss+xml"),
                                ("etag", "\"etag-budget-v1\""),
                            ],
                            xml,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/post/{id}",
                get(move |axum::extract::Path(id): axum::extract::Path<String>| {
                    let origin = post_origin.clone();
                    async move {
                        let mut imgs = String::new();
                        for k in 0..20 {
                            imgs.push_str(&format!(
                                "<img src=\"https://img.example.com/ft-{id}-{k}.jpg\" />"
                            ));
                        }
                        let body_text = "这是一段足够长的全文正文，用于验证先确定最终正文版本再入队图片，避免摘要图浪费单轮一百二十张图片预算并确保最终版本图片全部落库。".repeat(6);
                        let html = format!(
                            "<!doctype html><html><body><article><p>{body_text}</p>{imgs}<p>{origin}</p></article></body></html>"
                        );
                        (StatusCode::OK, [("content-type", "text/html")], html).into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Part A (P1-3): 5 entries (22 summary imgs each) ALL auto-upgrade to full text (20 ft imgs each = 100 total).
        // Under 120-image budget, ZERO summary images (`rss-*`) are enqueued, ALL 100 rev-2 images (`ft-*`)
        // are enqueued via low-priority `rss_rx` (ZERO on `clip_rx`), and attach cleanly to `article_media`!
        let (mq, mut clip_rx, mut rss_rx) = MediaCacheQueue::new_with_channels_for_test(16, 64);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);

        let added = svc
            .add_feed(AddFeedInput {
                url: format!("{base_origin}/feed.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(true),
            })
            .await
            .unwrap();
        let refresh = added.initial_refresh.unwrap();
        assert_eq!(refresh.added_count, 5);
        assert_eq!(refresh.linked_count, 0);
        // Exactly 5 x 20 = 100 final rev-2 images queued (zero wasted on discarded summary images,
        // zero duplicate re-queues from same-round backfill, and ETag cleanly committed!).
        assert_eq!(refresh.media_queued_count, 100);
        let rec_part_a = db.get_feed_record(added.feed.id.clone()).await.unwrap().unwrap();
        assert_eq!(rec_part_a.etag.as_deref(), Some("\"etag-budget-v1\""));
        assert!(
            clip_rx.try_recv().is_err(),
            "Auto full-text must enqueue strictly via rss_tx, never clip_tx"
        );
        let mut unique_rev2_pairs: HashSet<(String, String)> = HashSet::new();
        while let Ok(item) = rss_rx.try_recv() {
            let job = item.job;
            assert_eq!(
                job.expected_content_revision, 2,
                "Every queued job must target final content_revision == 2, never discarded rev 1"
            );
            for url in job.urls {
                assert!(
                    url.contains("/ft-"),
                    "Discarded summary image URL must NEVER consume budget: {url}"
                );
                unique_rev2_pairs.insert((job.article_id.clone(), url));
            }
        }
        assert_eq!(
            unique_rev2_pairs.len(),
            100,
            "All 5 upgraded articles' 20 full-text images (100 total) must be enqueued at rev 2"
        );

        // Simulate worker binding all 100 rev-2 images to `article_media` and verify 5 x 20 = 100 attached!
        let synth = crate::media::generate_synthetic_stress_image(db.media_root(), 0).unwrap();
        for (aid, url) in &unique_rev2_pairs {
            let mut m = synth.clone();
            m.original_url = url.clone();
            let attached = db.attach_media_to_article(aid.clone(), 2, m).await.unwrap();
            assert!(attached, "Rev-2 full-text image must attach cleanly");
        }
        let articles = db
            .list_articles(crate::models::ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(added.feed.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(articles.items.len(), 5);
        for art in &articles.items {
            let media = db.get_article_media(art.id.clone()).await.unwrap().unwrap();
            assert_eq!(media.content_revision, 2);
            assert_eq!(media.media_map.len(), 20);
        }

        // Part B (P1-3 + P1-4): Saturation (`rss_cap = 1`) defers ETag AND subsequent refresh backfills;
        // AND even when feed later returns HTTP 304 Not Modified, uncached rev-2 images STILL backfill!
        let dir2 = tempfile::tempdir().unwrap();
        let db2 = Database::open(dir2.path()).unwrap();
        let (mq_sat, _clip2, mut rss_rx2) = MediaCacheQueue::new_with_channels_for_test(4, 1);
        let svc2 = RssService::new_allow_loopback_for_test(db2.clone(), mq_sat, None);

        let added2 = svc2
            .add_feed(AddFeedInput {
                url: format!("{base_origin}/feed.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(true),
            })
            .await
            .unwrap();
        let feed2_id = added2.feed.id.clone();
        // Only 1 of 5 jobs fit in rss_cap=1 -> media_incomplete = true -> ETag NOT committed!
        assert_eq!(added2.initial_refresh.unwrap().media_queued_count, 20);
        let rec_after_sat = db2.get_feed_record(feed2_id.clone()).await.unwrap().unwrap();
        assert!(
            rec_after_sat.etag.is_none() && rec_after_sat.etag_source_url.is_none(),
            "Saturated media queue MUST NOT commit ETag/etag_source_url"
        );
        let _ = rss_rx2.try_recv();

        // Next refresh with a roomy queue backfills ALL 100 rev-2 images from persisted `content_markdown`!
        let (mq_roomy, _clip3, mut rss_rx3) = MediaCacheQueue::new_with_channels_for_test(4, 32);
        let svc3 = RssService::new_allow_loopback_for_test(db2.clone(), mq_roomy, None);

        let retry = svc3.refresh_feed(feed2_id.clone()).await.unwrap();
        assert!(!retry.not_modified, "Must NOT hit 304 after saturated round");
        assert_eq!(retry.added_count, 0);
        assert_eq!(retry.linked_count, 0);
        assert_eq!(retry.skipped_count, 5);
        assert_eq!(retry.media_queued_count, 100);
        let mut backfilled_urls = Vec::new();
        while let Ok(item) = rss_rx3.try_recv() {
            let job = item.job;
            assert_eq!(job.expected_content_revision, 2);
            backfilled_urls.extend(job.urls);
        }
        assert_eq!(backfilled_urls.len(), 100);
        assert!(backfilled_urls.iter().all(|u| u.contains("/ft-")));

        // Now ETag IS committed; next refresh hits HTTP 304 Not Modified, yet STILL backfills
        // unattached rev-2 images from `content_markdown`!
        let rec_after_ok = db2.get_feed_record(feed2_id.clone()).await.unwrap().unwrap();
        assert_eq!(rec_after_ok.etag.as_deref(), Some("\"etag-budget-v1\""));

        let retry_304 = svc3.refresh_feed(feed2_id.clone()).await.unwrap();
        assert!(retry_304.not_modified);
        assert_eq!(
            retry_304.media_queued_count, 100,
            "HTTP 304 refresh must still backfill uncached rev-2 images from persisted content_markdown"
        );
        let before = db2
            .get_feed_record(feed2_id.clone())
            .await
            .unwrap()
            .unwrap();
        rusqlite::Connection::open(dir2.path().join("kuu.sqlite"))
            .unwrap()
            .execute_batch("UPDATE feeds SET last_success_at=123; DROP TABLE article_pending_media")
            .unwrap();
        let failed = svc3.refresh_feed(feed2_id.clone()).await.unwrap();
        assert!(failed.error.is_some());
        let after = db2.get_feed_record(feed2_id).await.unwrap().unwrap();
        assert_eq!(before.etag, after.etag);
        assert_eq!(after.item.last_success_at, Some(123));
    }

    #[tokio::test]
    async fn queued_media_late_success_and_failure_leave_new_generation_untouched() {
        use crate::media::MediaJobKind;
        for succeeds in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::open(dir.path()).unwrap();
            let other = Database::open(dir.path()).unwrap();
            let id = db
                .list_articles(Default::default())
                .await
                .unwrap()
                .items
                .remove(0)
                .id;
            let c = rusqlite::Connection::open(dir.path().join("kuu.sqlite")).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/image", listener.local_addr().unwrap());
            let (entered, mut calls) = tokio::sync::mpsc::channel(2);
            let release = Arc::new(tokio::sync::Notify::new());
            let gate = release.clone();
            let count = Arc::new(AtomicUsize::new(0));
            let app = Router::new().route(
                "/image",
                get(move || {
                    let (gate, entered) = (gate.clone(), entered.clone());
                    let number = count.fetch_add(1, Ordering::SeqCst);
                    async move {
                        entered.send(number).await.unwrap();
                        if number == 0 {
                            gate.notified().await;
                            if !succeeds {
                                return StatusCode::NOT_FOUND.into_response();
                            }
                        }
                        ([("content-type", "image/png")], make_valid_test_png_bytes())
                            .into_response()
                    }
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let events = Arc::new(Mutex::new(Vec::new()));
            let log = events.clone();
            let queue = MediaCacheQueue::notifying_queue_for_test(
                db.clone(),
                Arc::new(move |_, g| log.lock().unwrap().push(g)),
            );
            db.enqueue_pending_media_rows(0, id.clone(), 1, vec![url.clone()], None, true)
                .await
                .unwrap();
            let job = |g| ImageJob {
                article_id: id.clone(),
                expected_trash_generation: g,
                expected_content_revision: 1,
                urls: vec![url.clone()],
                kind: MediaJobKind::ManualRetry,
            };
            assert_eq!(queue.enqueue_clip(job(0)), EnqueueResult::Enqueued);
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(5), calls.recv())
                    .await
                    .unwrap(),
                Some(0)
            );
            other
                .delete_article(other.delete_preview(id.clone(), 0).await.unwrap())
                .await
                .unwrap();
            other.restore(id.clone(), 1).await.unwrap();
            let rows = || {
                c.query_row("SELECT attempt_count,next_retry_at,last_error,(SELECT count(*) FROM article_media),(SELECT count(*) FROM media_assets),(SELECT lead_image_hash FROM articles LIMIT 1) FROM article_pending_media WHERE article_id=?", [&id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, usize>(3)?,
                        r.get::<_, usize>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                })
                .unwrap()
            };
            let before = rows();
            release.notify_one();
            assert!(
                queue
                    .wait_until_idle(std::time::Duration::from_secs(10))
                    .await
            );
            assert_eq!(before, rows());
            assert!(events.lock().unwrap().is_empty());
            assert_eq!(queue.enqueue_clip(job(1)), EnqueueResult::Enqueued);
            assert!(
                queue
                    .wait_until_idle(std::time::Duration::from_secs(10))
                    .await
            );
            assert_eq!(calls.try_recv().unwrap(), 1);
            assert_eq!(*events.lock().unwrap(), [1]);
            assert_eq!(
                db.get_article(id).await.unwrap().unwrap().media_map.len(),
                1
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn scheduled_pause_during_304_backfill_and_fulltext_generation_race() {
        use crate::db::Eligibility;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let other = Database::open(dir.path()).unwrap();
        let c = rusqlite::Connection::open(dir.path().join("kuu.sqlite")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let xml=format!("<rss version='2.0'><channel><title>Test</title><link>{base}</link><item><guid>g</guid><title>Title</title><link>{base}/post</link><description>简介</description></item></channel></rss>");
        let gate = Arc::new(tokio::sync::Notify::new());
        let resume = gate.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let app = Router::new()
            .route(
                "/rss",
                get(move |h: AxumHeaders| {
                    let xml = xml.clone();
                    async move {
                        if h.contains_key("if-none-match") {
                            (StatusCode::NOT_MODIFIED, [("etag", "\"new\"")]).into_response()
                        } else {
                            (
                                [("content-type", "application/rss+xml"), ("etag", "\"old\"")],
                                xml,
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/post",
                get(move || {
                    let resume = resume.clone();
                    let tx = tx.clone();
                    async move {
                        tx.send(()).await.unwrap();
                        resume.notified().await;
                        (
                            [("content-type", "text/html")],
                            format!(
                                "<article><h1>Title</h1><p>{}</p></article>",
                                "足够完整的正文内容和技术说明。".repeat(100)
                            ),
                        )
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mq, _, _) = MediaCacheQueue::new_with_channels_for_test(4, 4);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);
        let feed = svc
            .add_feed(AddFeedInput {
                url: format!("{base}/rss"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(false),
            })
            .await
            .unwrap()
            .feed
            .id;
        let id: String = c
            .query_row("SELECT article_id FROM feed_entries", [], |r| r.get(0))
            .unwrap();
        c.execute_batch("UPDATE feeds SET last_success_at=77,fetch_full_text=1;
        INSERT INTO article_pending_media(article_id,content_revision,original_url,next_retry_at,created_at) SELECT article_id,1,'https://cdn.example.org/a',9000000000000,1 FROM feed_entries").unwrap();
        let task = {
            let s = svc.clone();
            let f = feed.clone();
            tokio::spawn(async move {
                s.refresh_feed_internal(f, RefreshTrigger::Scheduled)
                    .await
                    .unwrap()
            })
        };
        let timeout = std::time::Duration::from_secs(8);
        tokio::time::timeout(timeout, rx.recv())
            .await
            .unwrap()
            .unwrap();
        c.execute_batch("UPDATE feeds SET enabled=0").unwrap();
        gate.notify_one();
        assert!(task.await.unwrap().not_modified);
        let record = db.get_feed_record(feed.clone()).await.unwrap().unwrap();
        assert_eq!(record.etag.as_deref(), Some("\"old\""));
        assert_eq!(record.item.last_success_at, Some(77));
        assert_eq!(
            db.check_feed_article_active(feed.clone(), id.clone(), true, 0, 1, true)
                .await
                .unwrap(),
            Eligibility::FeedUnavailable
        );
        assert!(svc.refresh_feed(feed.clone()).await.unwrap().not_modified);
        assert_eq!(
            db.get_feed_record(feed.clone())
                .await
                .unwrap()
                .unwrap()
                .etag
                .as_deref(),
            Some("\"new\"")
        );
        c.execute_batch("UPDATE feeds SET enabled=1").unwrap();
        for g in 0..2 {
            let task = {
                let s = svc.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    if g == 0 {
                        s.fetch_article_full_text(g, id, 1).await
                    } else {
                        s.fetch_article_full_text_auto_for_reader(g, id, 1).await
                    }
                })
            };
            tokio::time::timeout(timeout, rx.recv())
                .await
                .unwrap()
                .unwrap();
            other
                .delete_article(other.delete_preview(id.clone(), g).await.unwrap())
                .await
                .unwrap();
            assert_eq!(
                svc.fetch_article_full_text(g, id.clone(), 1)
                    .await
                    .unwrap_err(),
                "StaleGeneration"
            );
            other.restore(id.clone(), g + 1).await.unwrap();
            assert_eq!(
                svc.fetch_article_full_text_auto_for_reader(g, id.clone(), 1)
                    .await
                    .unwrap_err(),
                "StaleGeneration"
            );
            assert_eq!(
                db.check_feed_article_active(feed.clone(), id.clone(), true, g, 1, true)
                    .await
                    .unwrap(),
                Eligibility::StaleGeneration
            );
            gate.notify_one();
            assert_eq!(task.await.unwrap().unwrap_err(), "StaleGeneration");
            assert_eq!(
                db.get_article(id.clone())
                    .await
                    .unwrap()
                    .unwrap()
                    .summary
                    .content_revision,
                1
            );
        }
        let due = || {
            c.query_row("SELECT next_retry_at FROM article_pending_media WHERE article_id=?", [&id], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(
            db.check_feed_article_active(feed.clone(), id.clone(), true, 2, 2, true)
                .await
                .unwrap(),
            Eligibility::ArticleUnavailable
        );
        assert_eq!(due(), 9000000000000);
        assert_eq!(
            db.check_feed_article_active(feed, id.clone(), true, 2, 1, true)
                .await
                .unwrap(),
            Eligibility::Eligible
        );
        assert_eq!(due(), 0);
        server.abort();
    }
    #[tokio::test]
    async fn soft_delete_first_entry_while_fetching_does_not_abort_feed() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let other = Database::open(dir.path()).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let xml=format!("<rss version='2.0'><channel><title>Feed</title><link>{base}</link>{}</channel></rss>",(1..=3).map(|i|format!("<item><guid>{i}</guid><title>{i}</title><link>{base}/{i}</link><description>摘要</description></item>")).collect::<String>());
        let app = Router::new()
            .route(
                "/rss",
                get(move || async move { ([("content-type", "application/rss+xml")], xml) }),
            )
            .fallback(get(move |uri: axum::http::Uri| {
                let db = other.clone();
                async move {
                    if uri.path() == "/1" {
                        let articles = db.list_articles(Default::default()).await.unwrap();
                        let first = articles
                            .items
                            .iter()
                            .find(|a| a.original_url.ends_with("/1"))
                            .unwrap();
                        db.delete_article(db.delete_preview(first.id.clone(), 0).await.unwrap())
                            .await
                            .unwrap();
                    }
                    StatusCode::BAD_GATEWAY
                }
            }));
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let (mq, _, _) = MediaCacheQueue::new_with_channels_for_test(4, 4);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);
        let added = svc
            .add_feed(AddFeedInput {
                url: format!("{base}/rss"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(true),
            })
            .await
            .unwrap();
        let result = added.initial_refresh.unwrap();
        assert_eq!(result.error, None);
        assert_eq!(result.added_count, 3);
        assert_eq!(db.trash_page(None, None).await.unwrap().len(), 1);
        assert_eq!(db.get_rss_stats().await.unwrap().total_rss_articles, 2);
        svc.mark_auto_fulltext_attempted("feed", "id", 0);
        assert!(!svc.is_auto_fulltext_attempted("feed", "id", 1));
    }
    #[tokio::test]
    async fn add_feed_preallocates_lock_and_cross_origin_redirect_binds_etag_source_url() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        // Target origin serves RSS + checks ETag; entry origin redirects cross-origin to target!
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = target_hits.clone();
        let target_app = Router::new().route(
            "/real-feed.xml",
            get(move |headers: AxumHeaders| {
                let hits = hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if headers
                        .get("if-none-match")
                        .and_then(|v| v.to_str().ok())
                        == Some("\"redir-etag-1\"")
                    {
                        return (StatusCode::NOT_MODIFIED, [("etag", "\"redir-etag-1\"")])
                            .into_response();
                    }
                    let xml = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Redirected Feed</title><link>https://redir.example.com</link><item><guid>r1</guid><title>条目1</title><link>https://redir.example.com/1</link><description>内容</description></item></channel></rss>";
                    (
                        StatusCode::OK,
                        [
                            ("content-type", "application/rss+xml"),
                            ("etag", "\"redir-etag-1\""),
                        ],
                        xml,
                    )
                        .into_response()
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(target_listener, target_app).await;
        });

        let target_url = format!("http://{target_addr}/real-feed.xml");
        let entry_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let entry_addr = entry_listener.local_addr().unwrap();
        let loc = target_url.clone();
        let entry_app = Router::new().route(
            "/entry.xml",
            get(move |headers: AxumHeaders| {
                let loc = loc.clone();
                async move {
                    // Entry origin MUST NEVER receive target origin's ETag!
                    if headers.contains_key("if-none-match") {
                        return (StatusCode::BAD_REQUEST, "leaked etag to entry origin")
                            .into_response();
                    }
                    (StatusCode::MOVED_PERMANENTLY, [("location", loc)]).into_response()
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(entry_listener, entry_app).await;
        });

        let (mq, _c, _r) = MediaCacheQueue::new_with_channels_for_test(4, 16);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);

        let added = svc
            .add_feed(AddFeedInput {
                url: format!("http://{entry_addr}/entry.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(false),
            })
            .await
            .unwrap();
        assert!(!added.already_subscribed);
        let init_ref = added.initial_refresh.unwrap();
        assert_eq!(init_ref.added_count, 1);
        assert_eq!(init_ref.linked_count, 0);

        // Verify etag_source_url was bound to the redirected target URL!
        let rec = db.get_feed_record(added.feed.id.clone()).await.unwrap().unwrap();
        assert_eq!(rec.etag.as_deref(), Some("\"redir-etag-1\""));
        assert_eq!(rec.etag_source_url.as_deref(), Some(target_url.as_str()));

        // Second refresh follows redirect without leaking ETag to entry_addr, sends ETag to
        // target_addr, and cleanly receives 304 Not Modified!
        let second = svc.refresh_feed(added.feed.id.clone()).await.unwrap();
        assert!(second.not_modified);
        assert!(second.error.is_none());
        assert_eq!(target_hits.load(Ordering::SeqCst), 2);

        // P1-6: Adding a second feed that serves the SAME article URL MUST report `linked_count == 1`
        // (and `added_count == 0, skipped_count == 0`)!
        let added_second_feed = svc
            .add_feed(AddFeedInput {
                url: target_url.clone(),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(false),
            })
            .await
            .unwrap();
        let second_feed_init = added_second_feed.initial_refresh.unwrap();
        assert_eq!(second_feed_init.added_count, 0);
        assert_eq!(second_feed_init.linked_count, 1);
        assert_eq!(second_feed_init.skipped_count, 0);

        // Also verify pre-flight auto full-text cancellation when fetch_full_text is off:
        let _ = db
            .update_feed(
                added.feed.id.clone(),
                UpdateFeedPatch {
                    fetch_full_text: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let articles = db
            .list_articles(crate::models::ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(added.feed.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        let resolved = svc
            .fetch_article_full_text_auto_resolve(
                0,
                added.feed.id.clone(),
                articles.items[0].id.clone(),
                1,
            )
            .await
            .unwrap();
        assert!(resolved.is_none());
    }

    #[tokio::test]
    async fn concurrent_add_feed_respects_global_4_way_refresh_semaphore() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_srv = in_flight.clone();
        let max_srv = max_in_flight.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");

        let app = Router::new().route(
            "/feed/{n}",
            get(move |axum::extract::Path(n): axum::extract::Path<usize>| {
                let cur_ref = in_flight_srv.clone();
                let max_ref = max_srv.clone();
                async move {
                    let cur = cur_ref.fetch_add(1, Ordering::SeqCst) + 1;
                    max_ref.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    cur_ref.fetch_sub(1, Ordering::SeqCst);
                    let xml = format!(
                        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Feed {n}</title><link>https://f{n}.example.com</link><item><guid>g-{n}</guid><title>T{n}</title><link>https://f{n}.example.com/1</link><description>Body {n}</description></item></channel></rss>"
                    );
                    (StatusCode::OK, [("content-type", "application/rss+xml")], xml).into_response()
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mq, _c, _r) = MediaCacheQueue::new_with_channels_for_test(4, 32);
        let svc = RssService::new_allow_loopback_for_test(db, mq, None);

        let mut handles = Vec::with_capacity(8);
        for i in 0..8 {
            let svc_clone = svc.clone();
            let url = format!("{origin}/feed/{i}");
            handles.push(tokio::spawn(async move {
                svc_clone
                    .add_feed(AddFeedInput {
                        url,
                        folder: None,
                        fetch_interval_min: Some(30),
                        fetch_full_text: Some(false),
                    })
                    .await
            }));
        }

        for h in handles {
            let res = h.await.unwrap().unwrap();
            assert!(!res.already_subscribed);
            assert_eq!(res.initial_refresh.unwrap().added_count, 1);
        }

        let peak = max_in_flight.load(Ordering::SeqCst);
        assert!(
            peak <= GLOBAL_REFRESH_CONCURRENCY,
            "Concurrent add_feed peak HTTP parallelism must be <= {GLOBAL_REFRESH_CONCURRENCY}, got {peak}"
        );
    }

    #[tokio::test]
    async fn opml_import_rejects_multibyte_url_crossing_2048_byte_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let mq = MediaCacheQueue::new(db.clone(), None);
        let svc = RssService::new(db.clone(), mq, None);

        // Construct a URL whose raw byte length is 2050 bytes (> 2048) with a 3-byte UTF-8 char '禅'
        // spanning bytes 2047..2050 — a naive UTF-8 truncation at 2049 bytes would round DOWN to 2047!
        let prefix = "https://example.com/";
        let pad_len = 2047 - prefix.len();
        let multibyte_oversized_url = format!("{prefix}{}禅", "a".repeat(pad_len));
        assert_eq!(multibyte_oversized_url.len(), 2050);

        let opml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <opml version="2.0">
              <body>
                <outline type="rss" text="Oversized Multibyte" xmlUrl="{multibyte_oversized_url}" />
              </body>
            </opml>"#
        );

        let res = svc.import_opml(opml).await.unwrap();
        assert_eq!(res.imported_count, 0);
        assert_eq!(res.invalid_count, 1);
        assert!(db.list_feeds().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_feed_preallocated_lock_blocks_concurrent_refresh_race_during_initial_ingest() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let feed_hits = Arc::new(AtomicUsize::new(0));
        let feed_hits_srv = feed_hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let origin_for_feed = origin.clone();

        let app = Router::new()
            .route(
                "/race-feed.xml",
                get(move || {
                    let hits = feed_hits_srv.clone();
                    let orig = origin_for_feed.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Race Feed</title><link>{orig}</link><item><guid>race-1</guid><title>竞态测试</title><link>{orig}/slow-post</link><description>短摘要</description></item></channel></rss>"
                        );
                        (StatusCode::OK, [("content-type", "application/rss+xml")], xml)
                            .into_response()
                    }
                }),
            )
            .route(
                "/slow-post",
                get(|| async {
                    // Hold initial ingest open briefly so a concurrent refresh_feed attempts to race
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let body = "这是完整的慢速抓取文章正文，用于测试首次添加订阅源时的预占锁防竞态机制。".repeat(6);
                    let html = format!("<!doctype html><html><body><article><p>{body}</p></article></body></html>");
                    (StatusCode::OK, [("content-type", "text/html")], html).into_response()
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mq, _c, _r) = MediaCacheQueue::new_with_channels_for_test(4, 16);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);

        let svc_add = svc.clone();
        let feed_url = format!("{origin}/race-feed.xml");
        let add_handle = tokio::spawn(async move {
            svc_add
                .add_feed(AddFeedInput {
                    url: feed_url,
                    folder: None,
                    fetch_interval_min: Some(30),
                    fetch_full_text: Some(true),
                })
                .await
        });

        // Wait until the feed row becomes visible in SQLite (during add_feed's slow initial ingest)
        let mut visible_feed_id = None;
        for _ in 0..40 {
            if let Ok(feeds) = db.list_feeds().await {
                if let Some(f) = feeds.first() {
                    visible_feed_id = Some(f.id.clone());
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let fid = visible_feed_id.expect("Feed row should become visible during initial ingest");

        // Concurrent refresh_feed MUST see the pre-allocated lock and refuse to race!
        let race_res = svc.refresh_feed(fid).await.unwrap();
        assert_eq!(race_res.error.as_deref(), Some("该订阅源正在刷新中"));

        let added = add_handle.await.unwrap().unwrap();
        assert_eq!(added.initial_refresh.unwrap().added_count, 1);
        // Only ONE HTTP GET to /race-feed.xml occurred!
        assert_eq!(feed_hits.load(Ordering::SeqCst), 1);
    }

    fn make_valid_test_png_bytes() -> Vec<u8> {
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2,
            2,
            image::Rgba([200, 180, 140, 255]),
        ));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        buf.into_inner()
    }

    #[tokio::test]
    async fn inflight_dedup_prevents_duplicate_http_downloads_across_concurrent_backfills() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let png_bytes = make_valid_test_png_bytes();
        let img_hits = Arc::new(AtomicUsize::new(0));
        let img_hits_srv = img_hits.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let feed_origin = origin.clone();

        let app = Router::new()
            .route(
                "/feed.xml",
                get(move || {
                    let orig = feed_origin.clone();
                    async move {
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Slow Img Feed</title><link>{orig}</link><item><guid>slow-1</guid><title>慢速图片去重测试</title><link>{orig}/post-1</link><description><![CDATA[<p>正文内容</p><img src=\"{orig}/slow.png\" />]]></description></item></channel></rss>"
                        );
                        (StatusCode::OK, [("content-type", "application/rss+xml")], xml)
                            .into_response()
                    }
                }),
            )
            .route(
                "/slow.png",
                get(move || {
                    let hits = img_hits_srv.clone();
                    let body = png_bytes.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        // Keep download genuinely in-flight while duplicate backfills & refreshes fire!
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        (StatusCode::OK, [("content-type", "image/png")], body).into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mq = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);

        let added = svc
            .add_feed(AddFeedInput {
                url: format!("{origin}/feed.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(false),
            })
            .await
            .unwrap();
        assert_eq!(added.initial_refresh.unwrap().media_queued_count, 1);

        // Immediately trigger duplicate feed-scoped backfill, global backfill, AND feed refresh
        // while `/slow.png` is actively downloading in-flight!
        let mut b1 = MAX_IMAGES_PER_FEED_REFRESH;
        let mut inc1 = false;
        let q1 = svc
            .backfill_pending_rss_media(Some(added.feed.id.clone()), false, &mut b1, &mut inc1)
            .await
            .unwrap();
        assert_eq!(
            q1, 0,
            "In-flight download must not be re-enqueued by feed backfill"
        );
        assert!(!inc1);

        let mut b2 = MAX_IMAGES_PER_FEED_REFRESH;
        let mut inc2 = false;
        let q2 = svc
            .backfill_pending_rss_media(None, true, &mut b2, &mut inc2)
            .await
            .unwrap();
        assert_eq!(
            q2, 0,
            "In-flight download must not be re-enqueued by global backfill"
        );
        assert!(!inc2);

        let dup_ref = svc.refresh_feed(added.feed.id.clone()).await.unwrap();
        assert_eq!(
            dup_ref.media_queued_count, 0,
            "Concurrent feed refresh must not re-enqueue in-flight image"
        );

        let articles = db
            .list_articles(crate::models::ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(added.feed.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        let art_id = articles.items[0].id.clone();

        // Wait until worker attaches the downloaded image
        let mut attached = false;
        for _ in 0..80 {
            if let Some(m) = db.get_article_media(art_id.clone()).await.unwrap() {
                if m.media_map.len() == 1 {
                    attached = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(attached, "Slow image should finish downloading and attach cleanly");
        assert_eq!(
            img_hits.load(Ordering::SeqCst),
            1,
            "In-flight dedup must guarantee strictly 1 HTTP GET despite concurrent backfills/refresh"
        );
        let remaining_pending = db
            .list_pending_media_for_backfill(None, true, Utc::now().timestamp_millis(), 50)
            .await
            .unwrap();
        assert!(
            remaining_pending.is_empty(),
            "Completed pending media row must be atomically deleted on attach"
        );
    }

    #[tokio::test]
    async fn pending_media_backfill_never_starves_51st_article_behind_50_cached_articles() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://starve.example.com/rss.xml".into(),
                canonical_feed_url: "https://starve.example.com/rss.xml".into(),
                site_url: None,
                title: "Anti-Starvation Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();

        let base_ts = Utc::now().timestamp_millis();
        let synth = crate::media::generate_synthetic_stress_image(db.media_root(), 0).unwrap();
        let mut art_51_id = String::new();
        let art_51_img = "https://cdn.starve.example.com/article-51-missing.png".to_string();

        // Insert 55 RSS articles: #0..#49 have NEWER timestamps & are ALREADY cached,
        // while #50 (the 51st article, older timestamp) still has an uncached pending image!
        for i in 0..55usize {
            let RssUpsertOutcome::Inserted { article_id, .. } = db
                .upsert_rss_item(
                    RssIngestArticle {
                        feed_id: feed.id.clone(),
                        guid: format!("starve-guid-{i:03}"),
                        original_url: format!("https://starve.example.com/post/{i}"),
                        canonical_url: format!("https://starve.example.com/post/{i}"),
                        title: format!("反饥饿测试文章 #{i}"),
                        author: None,
                        site_name: Some("Anti-Starvation Feed".into()),
                        published_at: None,
                        excerpt: "测试摘要".into(),
                        content_markdown: format!("![img](<https://cdn.starve.example.com/img-{i}.png>)\n\n正文 {i}"),
                        content_html: String::new(),
                        clipped_at: base_ts - (i as i64 * 1000),
                        pending_image_urls: Vec::new(),
                        referrer_url: None,
                        initial_pending_retry_at: 0,
                    },
                    false,
                )
                .await
                .unwrap()
            else {
                panic!("expected insert for article {i}");
            };

            if i < 50 {
                let url = format!("https://cdn.starve.example.com/img-{i}.png");
                let _ = db
                    .enqueue_pending_media_rows(
                        0,
                        article_id.clone(),
                        1,
                        vec![url.clone()],
                        None,
                        false,
                    )
                    .await
                    .unwrap();
                let mut m = synth.clone();
                m.original_url = url;
                assert!(db.attach_media_to_article(article_id, 1, m).await.unwrap());
            } else if i == 50 {
                art_51_id = article_id.clone();
                let _ = db
                    .enqueue_pending_media_rows(
                        0,
                        article_id,
                        1,
                        vec![art_51_img.clone()],
                        None,
                        false,
                    )
                    .await
                    .unwrap();
            }
        }

        let (mq, _clip_rx, mut rss_rx) = MediaCacheQueue::new_with_channels_for_test(4, 32);
        let svc = RssService::new(db.clone(), mq, None);

        let mut budget = MAX_IMAGES_PER_FEED_REFRESH;
        let mut incomplete = false;
        let queued = svc
            .backfill_pending_rss_media(None, true, &mut budget, &mut incomplete)
            .await
            .unwrap();

        assert_eq!(queued, 1, "51st article's missing image must be recovered in 1 backfill");
        assert!(!incomplete);
        let received = rss_rx.try_recv().expect("51st article job must be queued");
        assert_eq!(received.job.article_id, art_51_id);
        assert_eq!(received.job.expected_content_revision, 1);
        assert_eq!(received.job.urls, vec![art_51_img]);
    }

    #[tokio::test]
    async fn paused_feeds_skip_global_backfill_and_code_block_markdown_images_never_download() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let png_bytes = make_valid_test_png_bytes();
        let paused_hits = Arc::new(AtomicUsize::new(0));
        let fenced_hits = Arc::new(AtomicUsize::new(0));
        let inline_hits = Arc::new(AtomicUsize::new(0));
        let real_hits = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");

        let p_hits = paused_hits.clone();
        let f_hits = fenced_hits.clone();
        let i_hits = inline_hits.clone();
        let r_hits = real_hits.clone();
        let p_png = png_bytes.clone();
        let f_png = png_bytes.clone();
        let i_png = png_bytes.clone();
        let r_png = png_bytes.clone();
        let feed_origin = origin.clone();

        let app = Router::new()
            .route(
                "/paused.png",
                get(move || {
                    let h = p_hits.clone();
                    let b = p_png.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/code-fenced.png",
                get(move || {
                    let h = f_hits.clone();
                    let b = f_png.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/code-inline.png",
                get(move || {
                    let h = i_hits.clone();
                    let b = i_png.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/real.png",
                get(move || {
                    let h = r_hits.clone();
                    let b = r_png.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/code-feed.xml",
                get(move || {
                    let orig = feed_origin.clone();
                    async move {
                        let html_body = format!(
                            "<pre><code class=\"language-md\">![code]({orig}/code-fenced.png)</code></pre><p>行内示例：<code>![inline]({orig}/code-inline.png)</code></p><p>真实配图：</p><img src=\"{orig}/real.png\" alt=\"真实配图\" />"
                        );
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Code Safety Feed</title><link>{orig}</link><item><guid>code-safe-1</guid><title>Markdown 代码块安全测试</title><link>{orig}/code-post</link><description><![CDATA[{html_body}]]></description></item></channel></rss>"
                        );
                        (StatusCode::OK, [("content-type", "application/rss+xml")], xml)
                            .into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mq = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);

        // Part 1: Create a PAUSED feed (enabled = false) with pending media -> global backfill MUST send 0 requests!
        let (paused_feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: format!("{origin}/paused-feed.xml"),
                canonical_feed_url: format!("{origin}/paused-feed.xml"),
                site_url: None,
                title: "Paused Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();
        let _ = db
            .update_feed(
                paused_feed.id.clone(),
                UpdateFeedPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let RssUpsertOutcome::Inserted {
            article_id: paused_art_id,
            ..
        } = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: paused_feed.id.clone(),
                    guid: "paused-1".into(),
                    original_url: format!("{origin}/paused-post"),
                    canonical_url: format!("{origin}/paused-post"),
                    title: "已暂停订阅源文章".into(),
                    author: None,
                    site_name: Some("Paused Feed".into()),
                    published_at: None,
                    excerpt: "摘要".into(),
                    content_markdown: format!("![](<{origin}/paused.png>)"),
                    content_html: String::new(),
                    clipped_at: Utc::now().timestamp_millis(),
                    pending_image_urls: vec![format!("{origin}/paused.png")],
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap()
        else {
            panic!("expected insert");
        };
        let _ = paused_art_id;

        let mut b0 = MAX_IMAGES_PER_FEED_REFRESH;
        let mut inc0 = false;
        let q0 = svc
            .backfill_pending_rss_media(None, true, &mut b0, &mut inc0)
            .await
            .unwrap();
        assert_eq!(q0, 0, "Global backfill must skip paused (enabled=0) feeds");
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(paused_hits.load(Ordering::SeqCst), 0);

        // Part 2: Enabled feed whose entry has fenced & inline Markdown image examples + 1 real <img>
        let added = svc
            .add_feed(AddFeedInput {
                url: format!("{origin}/code-feed.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(false),
            })
            .await
            .unwrap();
        assert_eq!(added.initial_refresh.unwrap().media_queued_count, 1);

        let articles = db
            .list_articles(crate::models::ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(added.feed.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        let art_id = articles.items[0].id.clone();
        let detail = db.get_article(art_id.clone()).await.unwrap().unwrap();
        assert!(detail.content_markdown.contains("code-fenced.png"));
        assert!(detail.content_markdown.contains("code-inline.png"));

        // Wait until real.png attaches
        let mut attached = false;
        for _ in 0..80 {
            if let Some(m) = db.get_article_media(art_id.clone()).await.unwrap() {
                if m.media_map.contains_key(&format!("{origin}/real.png")) {
                    attached = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(attached, "Real <img> must download and attach");

        // Trigger another global backfill and confirm ZERO requests to fenced/inline/paused URLs!
        let mut b1 = MAX_IMAGES_PER_FEED_REFRESH;
        let mut inc1 = false;
        let q1 = svc
            .backfill_pending_rss_media(None, true, &mut b1, &mut inc1)
            .await
            .unwrap();
        assert_eq!(q1, 0);
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(real_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            fenced_hits.load(Ordering::SeqCst),
            0,
            "Markdown image syntax inside fenced code block must NEVER trigger HTTP download"
        );
        assert_eq!(
            inline_hits.load(Ordering::SeqCst),
            0,
            "Markdown image syntax inside inline code must NEVER trigger HTTP download"
        );
        assert_eq!(
            paused_hits.load(Ordering::SeqCst),
            0,
            "Paused feed must receive ZERO global backfill HTTP requests"
        );
    }

    #[tokio::test]
    async fn persistent_media_failures_apply_exponential_backoff_and_stop_immediate_retries() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let hits_500 = Arc::new(AtomicUsize::new(0));
        let hits_404 = Arc::new(AtomicUsize::new(0));
        let h500 = hits_500.clone();
        let h404 = hits_404.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let feed_origin = origin.clone();

        let app = Router::new()
            .route(
                "/always-500.png",
                get(move || {
                    let h = h500.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::INTERNAL_SERVER_ERROR, "upstream error").into_response()
                    }
                }),
            )
            .route(
                "/always-404.png",
                get(move || {
                    let h = h404.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::NOT_FOUND, "gone forever").into_response()
                    }
                }),
            )
            .route(
                "/err-feed.xml",
                get(move || {
                    let orig = feed_origin.clone();
                    async move {
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Error Media Feed</title><link>{orig}</link><item><guid>err-1</guid><title>退避测试文章</title><link>{orig}/err-post</link><description><![CDATA[<p>正文</p><img src=\"{orig}/always-500.png\" /><img src=\"{orig}/always-404.png\" />]]></description></item></channel></rss>"
                        );
                        (StatusCode::OK, [("content-type", "application/rss+xml")], xml)
                            .into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mq = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);

        let added = svc
            .add_feed(AddFeedInput {
                url: format!("{origin}/err-feed.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(false),
            })
            .await
            .unwrap();
        assert_eq!(added.initial_refresh.unwrap().media_queued_count, 2);

        // Wait until worker records BOTH failures into SQLite `article_pending_media`
        let db_path = dir.path().join("kuu.sqlite");
        let url_500 = format!("{origin}/always-500.png");
        let url_404 = format!("{origin}/always-404.png");
        let mut recorded_500: Option<(i64, i64)> = None;
        let mut recorded_404: Option<(i64, i64)> = None;

        for _ in 0..80 {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let r500: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT attempt_count, next_retry_at FROM article_pending_media WHERE original_url = ?1",
                    rusqlite::params![url_500],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            let r404: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT attempt_count, next_retry_at FROM article_pending_media WHERE original_url = ?1",
                    rusqlite::params![url_404],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            if matches!(r500, Some((c, _)) if c >= 1) && matches!(r404, Some((c, _)) if c >= 1) {
                recorded_500 = r500;
                recorded_404 = r404;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let now_after_1 = Utc::now().timestamp_millis();
        let (attempts_500, retry_at_500) = recorded_500.expect("500 failure must be persisted");
        let (attempts_404, retry_at_404) = recorded_404.expect("404 failure must be persisted");

        assert_eq!(attempts_500, 1, "Transient HTTP 500 increments attempt_count to 1");
        assert!(
            retry_at_500 > now_after_1,
            "Transient HTTP 500 must schedule future next_retry_at (60s exponential backoff)"
        );
        let delay_1 = retry_at_500 - now_after_1;
        assert!(
            (50_000..=65_000).contains(&delay_1),
            "First failure backoff should be ~60s, got {delay_1}ms"
        );
        assert_eq!(
            attempts_404,
            crate::db::MAX_MEDIA_RETRY_ATTEMPTS,
            "Permanent HTTP 404 must exhaust attempts immediately to stop all future retries"
        );
        assert!(retry_at_404 > now_after_1);

        // Immediately trigger BOTH feed-scoped and global backfills -> MUST queue 0 & send 0 requests!
        let mut b1 = MAX_IMAGES_PER_FEED_REFRESH;
        let mut i1 = false;
        let q1 = svc
            .backfill_pending_rss_media(Some(added.feed.id.clone()), false, &mut b1, &mut i1)
            .await
            .unwrap();
        let mut b2 = MAX_IMAGES_PER_FEED_REFRESH;
        let mut i2 = false;
        let q2 = svc
            .backfill_pending_rss_media(None, true, &mut b2, &mut i2)
            .await
            .unwrap();
        assert_eq!(
            q1, 0,
            "Backed-off / permanent failures must not retry immediately"
        );
        assert_eq!(
            q2, 0,
            "Global backfill must respect backoff and permanent failure cap"
        );

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(hits_500.load(Ordering::SeqCst), 1);
        assert_eq!(hits_404.load(Ordering::SeqCst), 1);

        // P2-1 exponential doubling check: rewind `next_retry_at` of the 500 URL to the past,
        // trigger attempt #2, and verify `attempt_count == 2` and `delay_2 >= delay_1 * 2` (~120s)!
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE article_pending_media SET next_retry_at = 0 WHERE original_url = ?1",
                rusqlite::params![url_500],
            )
            .unwrap();
        }
        let before_attempt_2 = Utc::now().timestamp_millis();
        let mut b3 = MAX_IMAGES_PER_FEED_REFRESH;
        let mut i3 = false;
        let q3 = svc
            .backfill_pending_rss_media(None, true, &mut b3, &mut i3)
            .await
            .unwrap();
        assert_eq!(
            q3, 1,
            "Due 500 URL must retry once (while permanent 404 stays skipped)"
        );

        let mut recorded_500_v2: Option<(i64, i64)> = None;
        for _ in 0..80 {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let r500: Option<(i64, i64)> = conn
                .query_row(
                    "SELECT attempt_count, next_retry_at FROM article_pending_media WHERE original_url = ?1",
                    rusqlite::params![url_500],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            if matches!(r500, Some((c, _)) if c >= 2) {
                recorded_500_v2 = r500;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let (attempts_2, retry_at_2) =
            recorded_500_v2.expect("Second 500 failure must persist attempt_count == 2");
        assert_eq!(attempts_2, 2);
        let delay_2 = retry_at_2 - before_attempt_2;
        assert!(
            delay_2 >= delay_1 * 2,
            "Exponential backoff must double on consecutive 500 failures: delay_1={delay_1}ms, delay_2={delay_2}ms"
        );
        assert_eq!(hits_500.load(Ordering::SeqCst), 2);
        assert_eq!(hits_404.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn crash_recovery_after_atomic_rss_upsert_recovers_summary_media_on_duplicate_restart() {
        let dir = tempfile::tempdir().unwrap();
        let png_bytes = make_valid_test_png_bytes();
        let img_hits = Arc::new(AtomicUsize::new(0));
        let img_hits_srv = img_hits.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let feed_origin = origin.clone();
        let summary_img_url = format!("{origin}/crash-summary.png");

        let app = Router::new()
            .route(
                "/crash-feed.xml",
                get(move || {
                    let orig = feed_origin.clone();
                    async move {
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Crash Recovery Feed</title><link>{orig}</link><item><guid>crash-guid-1</guid><title>崩溃恢复测试</title><link>{orig}/post-1</link><description><![CDATA[<p>短摘要</p><img src=\"{orig}/crash-summary.png\" />]]></description></item></channel></rss>"
                        );
                        (StatusCode::OK, [("content-type", "application/rss+xml")], xml)
                            .into_response()
                    }
                }),
            )
            .route(
                "/crash-summary.png",
                get(move || {
                    let h = img_hits_srv.clone();
                    let body = png_bytes.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], body).into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Phase 1: Simulate `upsert_rss_item` committing rev-1 article + 30s held-back pending
        // summary image for an auto-fulltext feed, then CRASHING (dropping Database) before full-text finishes!
        let (feed_id, art_id) = {
            let db1 = Database::open(dir.path()).unwrap();
            let (feed, _) = db1
                .create_feed(NewFeedRecord {
                    id: None,
                    url: format!("{origin}/crash-feed.xml"),
                    canonical_feed_url: format!("{origin}/crash-feed.xml"),
                    site_url: None,
                    title: "Crash Recovery Feed".into(),
                    description: String::new(),
                    folder: String::new(),
                    fetch_interval_min: 30,
                    fetch_full_text: true,
                })
                .await
                .unwrap();
            let now = Utc::now().timestamp_millis();
            let RssUpsertOutcome::Inserted { article_id, .. } = db1
                .upsert_rss_item(
                    RssIngestArticle {
                        feed_id: feed.id.clone(),
                        guid: "crash-guid-1".into(),
                        original_url: format!("{origin}/post-1"),
                        canonical_url: format!("{origin}/post-1"),
                        title: "崩溃恢复测试".into(),
                        author: None,
                        site_name: Some("Crash Recovery Feed".into()),
                        published_at: None,
                        excerpt: "短摘要".into(),
                        content_markdown: format!("![](<{summary_img_url}>)\n\n短摘要"),
                        content_html: String::new(),
                        clipped_at: now,
                        pending_image_urls: vec![summary_img_url.clone()],
                        referrer_url: Some(format!("{origin}/post-1")),
                        initial_pending_retry_at: now + 30_000,
                    },
                    false,
                )
                .await
                .unwrap()
            else {
                panic!("expected insert");
            };
            (feed.id, article_id)
        };

        // Phase 2: Reopen database after crash; feed refresh hits `Duplicate` (`skipped_count == 1`),
        // and inside the 30s holdback window nothing is eagerly downloaded yet!
        let db2 = Database::open(dir.path()).unwrap();
        let mq2 = MediaCacheQueue::new_allow_loopback_for_test(db2.clone(), None);
        let svc2 = RssService::new_allow_loopback_for_test(db2.clone(), mq2, None);

        let dup_res = svc2.refresh_feed(feed_id).await.unwrap();
        assert_eq!(dup_res.added_count, 0);
        assert_eq!(dup_res.skipped_count, 1);
        assert_eq!(dup_res.media_queued_count, 0);
        assert_eq!(img_hits.load(Ordering::SeqCst), 0);

        // Phase 3: Advance time past the 30s holdback window -> global backfill immediately recovers
        // the atomically persisted summary image and attaches it to `article_media`!
        {
            let conn = rusqlite::Connection::open(dir.path().join("kuu.sqlite")).unwrap();
            conn.execute(
                "UPDATE article_pending_media SET next_retry_at = 0 WHERE article_id = ?1",
                rusqlite::params![art_id],
            )
            .unwrap();
        }
        let mut budget = MAX_IMAGES_PER_FEED_REFRESH;
        let mut inc = false;
        let queued = svc2
            .backfill_pending_rss_media(None, true, &mut budget, &mut inc)
            .await
            .unwrap();
        assert_eq!(queued, 1);

        let mut attached = false;
        for _ in 0..80 {
            if let Some(m) = db2.get_article_media(art_id.clone()).await.unwrap() {
                if m.media_map.contains_key(&summary_img_url) {
                    attached = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            attached,
            "Atomically persisted summary image must recover after crash + Duplicate restart"
        );
        assert_eq!(img_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn pausing_or_unsubscribing_during_auto_fulltext_or_queued_autorss_sends_zero_http_requests() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let png_bytes = make_valid_test_png_bytes();

        // Barriers for (a) pause during auto full-text, (b) delete during auto full-text,
        // and (c) occupying all 4 media workers while an AutoRss job sits queued in rss_tx!
        let pause_entered = Arc::new(tokio::sync::Notify::new());
        let pause_release = Arc::new(tokio::sync::Notify::new());
        let del_entered = Arc::new(tokio::sync::Notify::new());
        let del_release = Arc::new(tokio::sync::Notify::new());
        let hold_count = Arc::new(AtomicUsize::new(0));
        let hold_all_entered = Arc::new(tokio::sync::Notify::new());
        let hold_release = Arc::new(tokio::sync::Notify::new());

        let summary_pause_hits = Arc::new(AtomicUsize::new(0));
        let summary_del_hits = Arc::new(AtomicUsize::new(0));
        let queued_autorss_hits = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");

        let orig_p = origin.clone();
        let orig_d = origin.clone();
        let pe = pause_entered.clone();
        let pr = pause_release.clone();
        let de = del_entered.clone();
        let dr = del_release.clone();
        let hc = hold_count.clone();
        let hae = hold_all_entered.clone();
        let hr = hold_release.clone();
        let sph = summary_pause_hits.clone();
        let sdh = summary_del_hits.clone();
        let qah = queued_autorss_hits.clone();
        let png_p = png_bytes.clone();
        let png_d = png_bytes.clone();
        let png_q = png_bytes.clone();
        let png_h = png_bytes.clone();
        let png_s = png_bytes.clone();

        let app = Router::new()
            .route(
                "/feed-pause.xml",
                get(move || {
                    let orig = orig_p.clone();
                    async move {
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Pause Barrier Feed</title><link>{orig}</link><item><guid>p-1</guid><title>暂停屏障测试</title><link>{orig}/post-pause</link><description><![CDATA[<p>短摘要</p><img src=\"{orig}/summary-pause.png\" />]]></description></item></channel></rss>"
                        );
                        (StatusCode::OK, [("content-type", "application/rss+xml")], xml)
                            .into_response()
                    }
                }),
            )
            .route(
                "/post-pause",
                get(move || {
                    let entered = pe.clone();
                    let release = pr.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        let body = "完整正文内容用于验证暂停屏障中断自动全文与摘要图回退。".repeat(8);
                        let html = format!("<!doctype html><html><body><article><p>{body}</p></article></body></html>");
                        (StatusCode::OK, [("content-type", "text/html")], html).into_response()
                    }
                }),
            )
            .route(
                "/summary-pause.png",
                get(move || {
                    let h = sph.clone();
                    let b = png_p.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/feed-del.xml",
                get(move || {
                    let orig = orig_d.clone();
                    async move {
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>Delete Barrier Feed</title><link>{orig}</link><item><guid>d-1</guid><title>退订屏障测试</title><link>{orig}/post-del</link><description><![CDATA[<p>短摘要</p><img src=\"{orig}/summary-del.png\" />]]></description></item></channel></rss>"
                        );
                        (StatusCode::OK, [("content-type", "application/rss+xml")], xml)
                            .into_response()
                    }
                }),
            )
            .route(
                "/post-del",
                get(move || {
                    let entered = de.clone();
                    let release = dr.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        let body = "完整正文内容用于验证退订屏障中断自动全文与摘要图回退。".repeat(8);
                        let html = format!("<!doctype html><html><body><article><p>{body}</p></article></body></html>");
                        (StatusCode::OK, [("content-type", "text/html")], html).into_response()
                    }
                }),
            )
            .route(
                "/summary-del.png",
                get(move || {
                    let h = sdh.clone();
                    let b = png_d.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/hold/{idx}",
                get(move || {
                    let cnt = hc.clone();
                    let all_in = hae.clone();
                    let rel = hr.clone();
                    let b = png_h.clone();
                    async move {
                        if cnt.fetch_add(1, Ordering::SeqCst) + 1 >= 4 {
                            all_in.notify_one();
                        }
                        rel.notified().await;
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/queued-autorss.png",
                get(move || {
                    let h = qah.clone();
                    let b = png_q.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/sentinel.png",
                get(move || {
                    let b = png_s.clone();
                    async move {
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mq = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq.clone(), None);

        // (a) Suspend auto full-text -> PAUSE feed (`enabled = false`) -> release -> 0 summary HTTP hits!
        let svc_a = svc.clone();
        let url_a = format!("{origin}/feed-pause.xml");
        let task_a = tokio::spawn(async move {
            svc_a
                .add_feed(AddFeedInput {
                    url: url_a,
                    folder: None,
                    fetch_interval_min: Some(30),
                    fetch_full_text: Some(true),
                })
                .await
        });
        pause_entered.notified().await;
        let feed_a_id = db
            .list_feeds()
            .await
            .unwrap()
            .into_iter()
            .find(|f| f.url == format!("{origin}/feed-pause.xml"))
            .expect("feed_a should exist while auto full-text is suspended")
            .id;
        let _ = db
            .update_feed(
                feed_a_id,
                UpdateFeedPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        pause_release.notify_one();
        let res_a = task_a.await.unwrap().unwrap();
        assert_eq!(res_a.initial_refresh.unwrap().media_queued_count, 0);

        // (b) Suspend auto full-text -> DELETE/UNSUBSCRIBE feed -> release -> 0 summary HTTP hits!
        let svc_b = svc.clone();
        let url_b = format!("{origin}/feed-del.xml");
        let task_b = tokio::spawn(async move {
            svc_b
                .add_feed(AddFeedInput {
                    url: url_b,
                    folder: None,
                    fetch_interval_min: Some(30),
                    fetch_full_text: Some(true),
                })
                .await
        });
        del_entered.notified().await;
        let feed_b_id = db
            .list_feeds()
            .await
            .unwrap()
            .into_iter()
            .find(|f| f.url == format!("{origin}/feed-del.xml"))
            .expect("feed_b should exist while auto full-text is suspended")
            .id;
        assert!(db.delete_feed(feed_b_id).await.unwrap());
        del_release.notify_one();
        let res_b = task_b.await.unwrap().unwrap();
        assert_eq!(res_b.initial_refresh.unwrap().media_queued_count, 0);

        // (c) Occupy all 4 media workers -> enqueue an `AutoRss` job -> PAUSE feed before download ->
        //     release workers -> worker pre-download DB recheck skips it with strictly 0 HTTP hits!
        let (feed_c, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: format!("{origin}/feed-c.xml"),
                canonical_feed_url: format!("{origin}/feed-c.xml"),
                site_url: None,
                title: "Queued AutoRss Pause Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();
        let queued_url = format!("{origin}/queued-autorss.png");
        let RssUpsertOutcome::Inserted {
            article_id: art_c_id,
            ..
        } = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed_c.id.clone(),
                    guid: "c-1".into(),
                    original_url: format!("{origin}/post-c"),
                    canonical_url: format!("{origin}/post-c"),
                    title: "排队任务暂停拦截".into(),
                    author: None,
                    site_name: Some("Feed C".into()),
                    published_at: None,
                    excerpt: "摘要".into(),
                    content_markdown: format!("![](<{queued_url}>)"),
                    content_html: String::new(),
                    clipped_at: Utc::now().timestamp_millis(),
                    pending_image_urls: vec![queued_url.clone()],
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap()
        else {
            panic!("expected insert");
        };

        // Spawn 4 manual hold jobs to occupy all 4 worker permits deterministically
        for i in 0..4usize {
            let clip = db
                .upsert_clip(crate::db::ClipOrigin::Browser, crate::models::ClipPayload {
                    url: format!("{origin}/hold-doc-{i}"),
                    title: format!("Hold {i}"),
                    author: None,
                    site_name: None,
                    published_at: None,
                    excerpt: None,
                    content_markdown: "hold".into(),
                    content_html: None,
                    tags: None,
                    status: None,
                    source_type: Some("clip".into()),
                    images: None,
                    force_overwrite: None,
                })
                .await
                .unwrap();
            assert_eq!(
                mq.enqueue_clip(ImageJob {
                    expected_trash_generation: 0,
                    article_id: clip.article.summary.id,
                    expected_content_revision: 1,
                    urls: vec![format!("{origin}/hold/{i}")],
                    kind: MediaJobKind::Manual,
                }),
                EnqueueResult::Enqueued
            );
        }
        hold_all_entered.notified().await;

        // Enqueue the AutoRss job while all 4 permits are busy (sits queued in rss_rx)
        assert_eq!(
            mq.enqueue_rss(ImageJob {
                expected_trash_generation: 0,
                article_id: art_c_id,
                expected_content_revision: 1,
                urls: vec![queued_url],
                kind: MediaJobKind::AutoRss {
                    feed_id: Some(feed_c.id.clone()),
                },
            }),
            EnqueueResult::Enqueued
        );

        // Pause feed C BEFORE the worker dequeues/downloads the queued AutoRss job!
        let _ = db
            .update_feed(
                feed_c.id,
                UpdateFeedPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        hold_release.notify_waiters();

        // Deterministically wait for ALL active media jobs (4 hold jobs + queued AutoRss job) to finish!
        assert!(
            mq.wait_until_idle(Duration::from_secs(5)).await,
            "MediaCacheQueue must drain cleanly to idle after hold release"
        );

        assert_eq!(
            summary_pause_hits.load(Ordering::SeqCst),
            0,
            "Pausing during auto full-text must send 0 summary image HTTP requests"
        );
        assert_eq!(
            summary_del_hits.load(Ordering::SeqCst),
            0,
            "Unsubscribing during auto full-text must send 0 summary image HTTP requests"
        );
        assert_eq!(
            queued_autorss_hits.load(Ordering::SeqCst),
            0,
            "Queued AutoRss job must send 0 HTTP requests after feed is paused"
        );
    }

    #[tokio::test]
    async fn worker_pre_download_recheck_skips_already_cached_and_backed_off_autorss_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let png_bytes = make_valid_test_png_bytes();

        let cached_hits = Arc::new(AtomicUsize::new(0));
        let backoff_hits = Arc::new(AtomicUsize::new(0));
        let ch = cached_hits.clone();
        let bh = backoff_hits.clone();
        let png1 = png_bytes.clone();
        let png2 = png_bytes.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");

        let app = Router::new()
            .route(
                "/already-cached.png",
                get(move || {
                    let h = ch.clone();
                    let b = png1.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            )
            .route(
                "/in-backoff.png",
                get(move || {
                    let h = bh.clone();
                    let b = png2.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: format!("{origin}/recheck.xml"),
                canonical_feed_url: format!("{origin}/recheck.xml"),
                site_url: None,
                title: "Pre-Download Recheck Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();

        let url_cached = format!("{origin}/already-cached.png");
        let url_backoff = format!("{origin}/in-backoff.png");
        let now = Utc::now().timestamp_millis();

        let RssUpsertOutcome::Inserted { article_id, .. } = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed.id.clone(),
                    guid: "recheck-1".into(),
                    original_url: format!("{origin}/post-recheck"),
                    canonical_url: format!("{origin}/post-recheck"),
                    title: "下载前复验测试".into(),
                    author: None,
                    site_name: Some("Recheck Feed".into()),
                    published_at: None,
                    excerpt: "摘要".into(),
                    content_markdown: format!("![](<{url_cached}>)\n\n![](<{url_backoff}>)"),
                    content_html: String::new(),
                    clipped_at: now,
                    pending_image_urls: vec![url_cached.clone(), url_backoff.clone()],
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap()
        else {
            panic!("expected insert");
        };

        // Mark `url_cached` already attached in `article_media`
        let mut synth = crate::media::generate_synthetic_stress_image(db.media_root(), 0).unwrap();
        synth.original_url = url_cached.clone();
        assert!(db
            .attach_media_to_article(article_id.clone(), 1, synth)
            .await
            .unwrap());

        // Mark `url_backoff` as transiently failed so `next_retry_at > now` (60s backoff)
        db.record_pending_media_failure(
            0,
            article_id.clone(),
            1,
            url_backoff.clone(),
            "HTTP status 500".into(),
            false,
        )
        .await
        .unwrap();

        // 1. Force-enqueue a stale snapshot `AutoRss` job containing BOTH URLs directly into worker!
        let mq = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);
        assert_eq!(
            mq.enqueue_rss(ImageJob {
                expected_trash_generation: 0,
                article_id: article_id.clone(),
                expected_content_revision: 1,
                urls: vec![url_cached.clone(), url_backoff.clone()],
                kind: MediaJobKind::AutoRss {
                    feed_id: Some(feed.id.clone()),
                },
            }),
            EnqueueResult::Enqueued
        );
        assert!(
            mq.wait_until_idle(Duration::from_secs(5)).await,
            "AutoRss pre-download recheck job must drain deterministically to idle"
        );

        // 2. P2-2: Force-enqueue a stale `ManualFeed` job for the backed-off URL (and even when
        //    feed is paused!) -> MUST also respect backoff and send 0 HTTP requests!
        let _ = db
            .update_feed(
                feed.id.clone(),
                UpdateFeedPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            mq.enqueue_rss(ImageJob {
                expected_trash_generation: 0,
                article_id,
                expected_content_revision: 1,
                urls: vec![url_cached, url_backoff],
                kind: MediaJobKind::ManualFeed { feed_id: feed.id },
            }),
            EnqueueResult::Enqueued
        );
        assert!(
            mq.wait_until_idle(Duration::from_secs(5)).await,
            "ManualFeed pre-download recheck job must drain deterministically to idle"
        );

        assert_eq!(
            cached_hits.load(Ordering::SeqCst),
            0,
            "Worker pre-download recheck must skip already-cached URL with 0 HTTP hits"
        );
        assert_eq!(
            backoff_hits.load(Ordering::SeqCst),
            0,
            "Worker pre-download recheck must skip backed-off URL under both AutoRss and ManualFeed with 0 HTTP hits"
        );
    }

    #[tokio::test]
    async fn auto_fulltext_db_failure_aborts_etag_commit_while_http_502_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let db_path = dir.path().join("kuu.sqlite");
        let png_bytes = make_valid_test_png_bytes();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let orig_f1 = origin.clone();
        let orig_f2 = origin.clone();
        let png_body = png_bytes.clone();

        let app = Router::new()
            .route(
                "/db-fail-feed.xml",
                get(move || {
                    let orig = orig_f1.clone();
                    async move {
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>DB Fail Feed</title><link>{orig}</link><item><guid>dbf-1</guid><title>DB错误不可吞</title><link>{orig}/full-ok</link><description><![CDATA[<p>短摘要A</p><img src=\"{orig}/summary-a.png\" />]]></description></item></channel></rss>"
                        );
                        (
                            StatusCode::OK,
                            [
                                ("content-type", "application/rss+xml"),
                                ("etag", "\"etag-must-not-commit\""),
                                ("last-modified", "Sat, 26 Dec 2026 10:00:00 GMT"),
                            ],
                            xml,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/full-ok",
                get(move || {
                    let orig = orig_f2.clone();
                    async move {
                        let body = "这是一段完整丰富的全文正文内容，用于触发 rev-2 写入并测试数据库触发器异常不可被吞掉。".repeat(6);
                        let html = format!(
                            "<!doctype html><html><body><article><p>{body}</p><img src=\"{orig}/ft-img.png\" /></article></body></html>"
                        );
                        (StatusCode::OK, [("content-type", "text/html")], html).into_response()
                    }
                }),
            )
            .route(
                "/http-502-feed.xml",
                get(move || {
                    let orig = origin.clone();
                    async move {
                        let xml = format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel><title>HTTP 502 Fallback Feed</title><link>{orig}</link><item><guid>f502-1</guid><title>网络失败正常回退</title><link>{orig}/full-502</link><description><![CDATA[<p>短摘要B</p><img src=\"{orig}/summary-b.png\" />]]></description></item></channel></rss>"
                        );
                        (
                            StatusCode::OK,
                            [
                                ("content-type", "application/rss+xml"),
                                ("etag", "\"etag-fallback-ok\""),
                            ],
                            xml,
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/full-502",
                get(|| async { (StatusCode::BAD_GATEWAY, "upstream bad gateway").into_response() }),
            )
            .route(
                "/summary-a.png",
                get(|| async { (StatusCode::OK, [("content-type", "image/png")], make_valid_test_png_bytes()).into_response() }),
            )
            .route(
                "/summary-b.png",
                get(move || {
                    let b = png_body.clone();
                    async move {
                        (StatusCode::OK, [("content-type", "image/png")], b).into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mq = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq.clone(), None);

        // Part 1: Install temporary SQLite trigger simulating DB failure when inserting rev-2 pending media
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER sim_rev2_pending_fail
                 BEFORE INSERT ON article_pending_media
                 WHEN NEW.content_revision = 2
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated rev2 pending insert failure');
                 END;",
            )
            .unwrap();
        }

        let feed1_url = format!("http://{addr}/db-fail-feed.xml");
        let added1 = svc
            .add_feed(AddFeedInput {
                url: feed1_url,
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(true),
            })
            .await
            .unwrap();
        let ref1 = added1.initial_refresh.unwrap();

        // DB error MUST NOT be swallowed: FeedRefreshResult.error is Some, ETag/last_modified/last_success_at NOT committed!
        assert!(
            ref1.error.as_deref().is_some_and(|e| e.contains("simulated rev2 pending insert failure")),
            "Auto full-text DB error must propagate to FeedRefreshResult.error, got {:?}",
            ref1.error
        );
        let rec1 = db.get_feed_record(added1.feed.id.clone()).await.unwrap().unwrap();
        assert!(rec1.etag.is_none(), "ETag must NOT be committed after DB error");
        assert!(rec1.last_modified.is_none(), "last_modified must NOT be committed after DB error");
        assert!(rec1.item.last_success_at.is_none(), "last_success_at must NOT be committed after DB error");

        // Rev-1 summary article & rev-1 pending media row MUST remain completely intact!
        let arts1 = db
            .list_articles(crate::models::ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(added1.feed.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(arts1.items.len(), 1);
        let art1 = db.get_article(arts1.items[0].id.clone()).await.unwrap().unwrap();
        assert_eq!(art1.summary.content_revision, 1);
        assert!(art1.content_markdown.contains("短摘要A"));
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let pending_rev1_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM article_pending_media WHERE article_id = ?1 AND content_revision = 1",
                    rusqlite::params![art1.summary.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(pending_rev1_cnt, 1, "Rev-1 pending media candidate must remain intact");
        }

        // Part 2: Drop trigger and test HTTP 502 fallback -> clean rev-1 fallback, error=None, ETag committed, summary image cached!
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TRIGGER sim_rev2_pending_fail;").unwrap();
        }

        let added2 = svc
            .add_feed(AddFeedInput {
                url: format!("http://{addr}/http-502-feed.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(true),
            })
            .await
            .unwrap();
        let ref2 = added2.initial_refresh.unwrap();
        assert!(ref2.error.is_none(), "HTTP 502 must fall back cleanly with error=None, got {:?}", ref2.error);
        assert_eq!(ref2.added_count, 1);
        assert_eq!(ref2.media_queued_count, 1);

        let rec2 = db.get_feed_record(added2.feed.id.clone()).await.unwrap().unwrap();
        assert_eq!(rec2.etag.as_deref(), Some("\"etag-fallback-ok\""));
        assert!(rec2.item.last_success_at.is_some());

        assert!(
            mq.wait_until_idle(Duration::from_secs(5)).await,
            "Summary fallback image download must drain deterministically to idle"
        );
        let arts2 = db
            .list_articles(crate::models::ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(added2.feed.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        let media2 = db.get_article_media(arts2.items[0].id.clone()).await.unwrap().unwrap();
        assert_eq!(media2.content_revision, 1);
        assert!(
            media2.media_map.contains_key(&format!("http://{addr}/summary-b.png")),
            "Fallback rev-1 summary image must be downloaded and attached"
        );
    }

    #[test]
    fn srcset_parser_handles_commas_in_substack_and_cloudinary_urls() {
        let base = Url::parse("https://designplusai.com/p/ai-design-patterns").unwrap();
        let substack_srcset = concat!(
            "https://substackcdn.com/image/fetch/$s_!84DF!,w_424,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fsubstack-post-media.s3.amazonaws.com%2Fpublic%2Fimages%2Fhero.jpeg 424w, ",
            "https://substackcdn.com/image/fetch/$s_!84DF!,w_848,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fsubstack-post-media.s3.amazonaws.com%2Fpublic%2Fimages%2Fhero.jpeg 848w, ",
            "https://substackcdn.com/image/fetch/$s_!84DF!,w_1456,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fsubstack-post-media.s3.amazonaws.com%2Fpublic%2Fimages%2Fhero.jpeg 1456w"
        );

        let picked = pick_best_srcset_candidate(substack_srcset, Some(&base)).unwrap();
        assert_eq!(
            picked.as_str(),
            "https://substackcdn.com/image/fetch/$s_!84DF!,w_1456,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fsubstack-post-media.s3.amazonaws.com%2Fpublic%2Fimages%2Fhero.jpeg"
        );
        assert!(
            !picked.as_str().contains("designplusai.com/p/fl_progressive"),
            "Must never split comma-containing CDN URLs into bogus relative paths"
        );

        // Also test full HTML-to-Markdown pipeline with Substack srcset + oversize 4000w cap preference
        let html = format!(
            r#"<article><p>Substack 实景图测试。</p>
            <img src="https://substackcdn.com/image/fetch/w_424,f_auto/https%3A%2F%2Fexample.com%2Fa.png" srcset="{substack_srcset}" alt="Substack图" />
            <img srcset="https://cdn.example.com/w_800,f_auto/pic.jpg 800w, https://cdn.example.com/w_1456,f_auto/pic.jpg 1456w, https://cdn.example.com/w_4440,f_auto/pic.jpg 4440w" alt="适度高清图" />
            <img srcset="https://cdn.example.com/a,1.png, https://cdn.example.com/b,2.png 2x" alt="无描述符逗号" />
            <img srcset="https://cdn.example.com/only,commas.png" alt="单图含逗号" />
            <img srcset="https://cdn.example.com/bad1.png 0w, https://cdn.example.com/bad2.png -2x, https://cdn.example.com/bad3.png 400w 2x" src="https://cdn.example.com/fallback-src.png" alt="非法描述符回退src" />
            </article>"#
        );
        let converted =
            html_to_markdown_with_images(&html, Some(&base), MAX_RSS_ENTRY_HTML_BYTES, None)
                .unwrap();

        assert_eq!(
            converted.image_urls,
            vec![
                "https://substackcdn.com/image/fetch/$s_!84DF!,w_1456,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fsubstack-post-media.s3.amazonaws.com%2Fpublic%2Fimages%2Fhero.jpeg",
                "https://cdn.example.com/w_1456,f_auto/pic.jpg",
                "https://cdn.example.com/b,2.png",
                "https://cdn.example.com/only,commas.png",
                "https://cdn.example.com/fallback-src.png",
            ]
        );

        // Unicode & strict WHATWG descriptor rejection without UTF-8 slicing panics (P1-1 / P2-1)
        assert_eq!(
            pick_best_srcset_candidate(
                "https://cdn.example.com/a.jpg 2倍, https://cdn.example.com/b.jpg 800w",
                Some(&base)
            )
            .unwrap()
            .as_str(),
            "https://cdn.example.com/b.jpg"
        );
        assert!(pick_best_srcset_candidate("https://cdn.example.com/a.jpg 宽", Some(&base)).is_none());
        assert!(pick_best_srcset_candidate("https://cdn.example.com/a.jpg ２Ｘ", Some(&base)).is_none());
        assert_eq!(
            pick_best_srcset_candidate(
                "https://cdn.example.com/a.jpg 1💥, https://cdn.example.com/b.jpg 2x",
                Some(&base)
            )
            .unwrap()
            .as_str(),
            "https://cdn.example.com/b.jpg"
        );
        // Strict WHATWG lowercase 'w'/'x' and strict positive float syntax (reject 400W, 2X, 1.x, .5x)
        assert!(pick_best_srcset_candidate("https://cdn.example.com/a.jpg 400W", Some(&base)).is_none());
        assert!(pick_best_srcset_candidate("https://cdn.example.com/a.jpg 2X", Some(&base)).is_none());
        assert!(pick_best_srcset_candidate("https://cdn.example.com/a.jpg 1.x", Some(&base)).is_none());
        assert!(pick_best_srcset_candidate("https://cdn.example.com/a.jpg .5x", Some(&base)).is_none());
        assert_eq!(
            pick_best_srcset_candidate("https://cdn.example.com/a.jpg 1.5x", Some(&base))
                .unwrap()
                .as_str(),
            "https://cdn.example.com/a.jpg"
        );

        // Full HTML -> Markdown with Unicode abnormal descriptors must never panic or disrupt sibling images
        let unicode_html = r#"<article><p>正文内容</p>
            <img srcset="https://cdn.example.com/a.jpg 宽" src="https://cdn.example.com/fallback-wide.jpg" alt="汉字回退" />
            <img srcset="https://cdn.example.com/bad.jpg 2倍, https://cdn.example.com/ok.jpg 800w" alt="跳过异常" />
            <img srcset="https://cdn.example.com/e.jpg 1💥, https://cdn.example.com/emoji-ok.jpg 2x" alt="Emoji安全" />
            </article>"#;
        let unicode_conv =
            html_to_markdown_with_images(unicode_html, Some(&base), MAX_RSS_ENTRY_HTML_BYTES, None)
                .unwrap();
        assert_eq!(
            unicode_conv.image_urls,
            vec![
                "https://cdn.example.com/fallback-wide.jpg",
                "https://cdn.example.com/ok.jpg",
                "https://cdn.example.com/emoji-ok.jpg",
            ]
        );

        // True 32 KiB truncation boundary tests (< 64 candidates so scanner actually reaches byte 32,768!):
        // (a) Trailing URL straddling byte 32,768 is dropped without emitting a cut half-URL
        let prefix = "https://cdn.example.com/good,1.png 800w, ";
        let pad_len = MAX_SRCSET_BYTES - prefix.len() - 18;
        let cut_url_srcset = format!(
            "{prefix}{}https://cdn.example.com/truncated-highres.png 1400w",
            " ".repeat(pad_len)
        );
        assert!(cut_url_srcset.len() > MAX_SRCSET_BYTES);
        assert_eq!(
            pick_best_srcset_candidate(&cut_url_srcset, Some(&base))
                .unwrap()
                .as_str(),
            "https://cdn.example.com/good,1.png"
        );

        // (b) Trailing descriptor straddling byte 32,768 is dropped cleanly
        let tail_url = "https://cdn.example.com/cut-desc.png ";
        let desc_pad = MAX_SRCSET_BYTES - prefix.len() - tail_url.len() - 2;
        let cut_desc_srcset = format!("{prefix}{}{tail_url}1400w", " ".repeat(desc_pad));
        assert!(cut_desc_srcset.len() > MAX_SRCSET_BYTES);
        assert_eq!(
            pick_best_srcset_candidate(&cut_desc_srcset, Some(&base))
                .unwrap()
                .as_str(),
            "https://cdn.example.com/good,1.png"
        );

        // (c) Multi-byte UTF-8 character straddling byte 32,768 must not panic
        let utf8_pad = MAX_SRCSET_BYTES - prefix.len() - 1;
        let cut_utf8_srcset = format!("{prefix}{}禅 1400w", " ".repeat(utf8_pad));
        assert!(cut_utf8_srcset.len() > MAX_SRCSET_BYTES);
        assert_eq!(
            pick_best_srcset_candidate(&cut_utf8_srcset, Some(&base))
                .unwrap()
                .as_str(),
            "https://cdn.example.com/good,1.png"
        );

        // (d) 65th candidate with higher resolution MUST be ignored by MAX_SRCSET_CANDIDATES = 64
        let mut sixty_five = String::new();
        for idx in 1..=64 {
            sixty_five.push_str(&format!("https://cdn.example.com/c{idx}.png 400w, "));
        }
        sixty_five.push_str("https://cdn.example.com/c65-ignored.png 1400w");
        assert!(sixty_five.len() < MAX_SRCSET_BYTES);
        let capped_picked = pick_best_srcset_candidate(&sixty_five, Some(&base)).unwrap();
        assert_eq!(capped_picked.as_str(), "https://cdn.example.com/c1.png");
    }

    #[tokio::test]
    async fn refresh_all_feeds_surfaces_per_feed_db_errors_in_results() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let mq = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);

        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel><title>Batch Feed</title><link>http://127.0.0.1/</link>
<item><guid>b-1</guid><title>Entry 1</title><link>http://127.0.0.1/e1</link><description>Hello</description></item>
</channel></rss>"#;

        let app = axum::Router::new().route(
            "/feed.xml",
            axum::routing::get({
                let xml = rss_xml.to_string();
                move |headers: axum::http::HeaderMap| {
                    let body = xml.clone();
                    async move {
                        if headers
                            .get("if-none-match")
                            .and_then(|v| v.to_str().ok())
                            == Some("\"v1\"")
                        {
                            return axum::response::Response::builder()
                                .status(304)
                                .header("ETag", "\"v1\"")
                                .body(axum::body::Body::empty())
                                .unwrap();
                        }
                        axum::response::Response::builder()
                            .status(200)
                            .header("Content-Type", "application/rss+xml")
                            .header("ETag", "\"v1\"")
                            .body(axum::body::Body::from(body))
                            .unwrap()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let feed = svc
            .add_feed(AddFeedInput {
                url: format!("http://{addr}/feed.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(false),
            })
            .await
            .unwrap()
            .feed;

        // Case 1: 304 Not Modified path fails committing metadata -> surfaced with not_modified=true & error=Some
        let db_path = dir.path().join("kuu.sqlite");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TRIGGER sim_feed_update_fail
                 BEFORE UPDATE ON feeds
                 BEGIN
                   SELECT RAISE(ABORT, 'simulated feed metadata update failure');
                 END;",
            )
            .unwrap();
        }

        let results_304 = svc.refresh_all_feeds().await.unwrap();
        assert_eq!(results_304.len(), 1);
        assert!(results_304[0].not_modified);
        assert!(
            results_304[0]
                .error
                .as_deref()
                .map(|e| e.contains("simulated feed metadata update failure"))
                .unwrap_or(false),
            "Expected 304 metadata commit failure in FeedRefreshResult.error, got {:?}",
            results_304[0].error
        );

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch("DROP TRIGGER sim_feed_update_fail;").unwrap();
        }

        // Case 2: Directly exercise `Ok(Err(err))` arm in `refresh_all_feeds` by closing `refresh_sem`
        // so `refresh_feed_internal` returns `Err("RSS refresh semaphore closed")` directly.
        svc.refresh_sem.close();
        let results_err = svc.refresh_all_feeds().await.unwrap();
        assert_eq!(
            results_err.len(),
            1,
            "Direct Err from refresh_feed_internal must NOT be silently dropped by refresh_all_feeds"
        );
        assert_eq!(results_err[0].feed_id, feed.id);
        assert_eq!(results_err[0].feed_title, "Batch Feed");
        assert!(
            results_err[0]
                .error
                .as_deref()
                .map(|e| e.contains("RSS refresh semaphore closed"))
                .unwrap_or(false),
            "Expected worker Err converted into FeedRefreshResult.error, got {:?}",
            results_err[0].error
        );
    }

    #[test]
    fn extract_main_html_prefers_post_content_over_outer_main_and_strips_blog_chrome() {
        let html = r##"<!doctype html>
<html>
<body>
  <main class="main">
    <div class="breadcrumbs"><a href="/">主页</a> » <a href="/posts/">文章</a></div>
    <article class="post-single">
      <header class="post-header">
        <div class="post-meta">2026-09-21 · 4 分钟 · 少楠</div>
      </header>
      <div class="toc"><p>目录导航项一与目录导航项二不应进入精读正文内容。</p></div>
      <div class="post-content">
        <h2>共鸣的来源<a class="headerlink" href="#heading">¶</a></h2>
        <p>前些日子带妻女去了乌镇旁边的濮院古镇。虽精美且出片，但内心丝毫没有波澜，所有场景都像被精密设计好的打卡舞台。</p>
        <p>还记得当年去乌镇戏剧节，反倒是印象深刻。巷道岸边突然就有人开始表演，所有人驻足，结束散去，仿佛从未发生。</p>
      </div>
      <div class="paginav"><p>上一篇：某某长文回顾与下一篇：另一篇推荐阅读链接。</p></div>
    </article>
  </main>
</body>
</html>"##;
        let conv =
            extract_main_html_and_convert(html, "https://shaonan.blog/posts/demo/").unwrap();
        assert!(conv.markdown.contains("前些日子带妻女去了乌镇旁边的濮院古镇"));
        assert!(conv.markdown.contains("还记得当年去乌镇戏剧节"));
        assert!(!conv.markdown.contains("主页"), "Breadcrumbs should be excluded: {}", conv.markdown);
        assert!(!conv.markdown.contains("目录导航项一"), "TOC should be excluded: {}", conv.markdown);
        assert!(!conv.markdown.contains("上一篇"), "Paginav should be excluded: {}", conv.markdown);
        assert!(!conv.markdown.contains("¶"), "Headerlink pilcrow should be stripped: {}", conv.markdown);
    }

    #[tokio::test]
    async fn add_feed_auto_detects_summary_only_feed_and_refresh_backfills_rev1_articles() {
        use axum::{routing::get, Router};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let queue = MediaCacheQueue::new(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), queue, None);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let origin_for_feed = origin.clone();

        let app = Router::new()
            .route(
                "/summary.xml",
                get(move || {
                    let o = origin_for_feed.clone();
                    async move {
                        format!(
                            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
  <title>Summary Blog</title>
  <link>{o}/</link>
  <item>
    <title>共鸣，在掌控之外</title>
    <link>{o}/posts/1</link>
    <guid>{o}/posts/1</guid>
    <description>同是古镇，为何一个让人念念不忘？阅读全文</description>
  </item>
  <item>
    <title>推到极致</title>
    <link>{o}/posts/2</link>
    <guid>{o}/posts/2</guid>
    <description>极端测试的价值在于测出天花板。继续阅读</description>
  </item>
</channel></rss>"#
                        )
                    }
                }),
            )
            .route(
                "/posts/1",
                get(|| async {
                    "<html><body><article><div class=\"post-content\"><p>这是第一篇完整抓取回来的长文正文内容，远超原始摘要字数，包含完整的故事细节与反思。</p><p>第二段继续展开关于古镇共鸣与失控瞬间的深度探讨，确保正文丰富完整。</p></div></article></body></html>"
                }),
            )
            .route(
                "/posts/2",
                get(|| async {
                    "<html><body><article><div class=\"post-content\"><p>这是第二篇完整抓取回来的长文正文内容，用资源买时间，用一次叠满条件的实验测出真实天花板。</p><p>第二段补充完整实验复盘与方法论总结，远长于原本的一句话摘要。</p></div></article></body></html>"
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. Explicit fetch_full_text=Some(false) stays summary-only (rev 1)
        let added_opt_out = svc
            .add_feed(AddFeedInput {
                url: format!("{origin}/summary.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: Some(false),
            })
            .await
            .unwrap();
        assert!(!added_opt_out.feed.fetch_full_text);
        let page_before = db
            .list_articles(crate::models::ArticleListQuery {
                feed_id: Some(added_opt_out.feed.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page_before.items.len(), 2);
        let first_id = page_before.items[0].id.clone();
        assert_eq!(
            db.get_article(first_id.clone())
                .await
                .unwrap()
                .unwrap()
                .summary.content_revision,
            1
        );

        // 2. Enabling fetch_full_text and refreshing MUST backfill existing rev-1 summary articles!
        db.update_feed(
            added_opt_out.feed.id.clone(),
            crate::models::UpdateFeedPatch {
                fetch_full_text: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        svc.clear_attempted_auto_fulltext(&added_opt_out.feed.id);
        let ref_res = svc
            .refresh_feed(added_opt_out.feed.id.clone())
            .await
            .unwrap();
        assert!(ref_res.error.is_none());

        for item in &page_before.items {
            let art = db.get_article(item.id.clone()).await.unwrap().unwrap();
            assert_eq!(
                art.summary.content_revision, 2,
                "Existing rev-1 summary article should be backfilled to rev 2"
            );
            assert!(art.content_markdown.contains("完整抓取回来的长文正文内容"));
        }

        // 3. Re-adding (after delete) with fetch_full_text=None auto-detects summary-only feed!
        db.delete_feed(added_opt_out.feed.id).await.unwrap();
        let added_auto = svc
            .add_feed(AddFeedInput {
                url: format!("{origin}/summary.xml"),
                folder: None,
                fetch_interval_min: Some(30),
                fetch_full_text: None,
            })
            .await
            .unwrap();
        assert!(
            added_auto.feed.fetch_full_text,
            "Summary-only RSS feed with fetch_full_text=None should auto-enable fetch_full_text"
        );
    }

    #[tokio::test]
    async fn auto_fulltext_for_reader_obeys_opt_out_and_keyset_backfill_reaches_42nd_article() {
        use axum::{routing::get, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let queue = MediaCacheQueue::new(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), queue, None);

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");

        let app = Router::new().route(
            "/post/42",
            get(move || {
                let h = hits_clone.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "<html><body><article><div class=\"post-content\"><p>这是第四十二篇存量文章的完整抓取正文，通过游标分页确保绝不会被前四十篇已尝试记录饿死。</p><p>第二段继续展开关于稳定游标分页与自动全文策略边界的完整技术说明。</p></div></article></body></html>"
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: format!("{origin}/feed.xml"),
                canonical_feed_url: format!("{origin}/feed.xml"),
                site_url: None,
                title: "Paged Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();

        let base_ts = Utc::now().timestamp_millis() - 100_000;
        let mut target_id = String::new();
        for i in 0..42_i64 {
            let url = if i == 0 {
                format!("{origin}/post/42")
            } else {
                format!("{origin}/post/{i}")
            };
            let RssUpsertOutcome::Inserted { article_id, .. } = db
                .upsert_rss_item(
                    RssIngestArticle {
                        feed_id: feed.id.clone(),
                        guid: format!("guid-{i}"),
                        original_url: url.clone(),
                        canonical_url: url,
                        title: format!("Article {i}"),
                        author: None,
                        site_name: Some("Paged Feed".into()),
                        published_at: None,
                        excerpt: "短摘要".into(),
                        content_markdown: "简短摘要。".into(),
                        content_html: String::new(),
                        clipped_at: base_ts + i * 1000,
                        pending_image_urls: Vec::new(),
                        referrer_url: None,
                        initial_pending_retry_at: 0,
                    },
                    false,
                )
                .await
                .unwrap()
            else {
                panic!("expected insert");
            };
            if i == 0 {
                target_id = article_id;
            } else {
                // Mark the 41 newer articles as already attempted so only the 42nd remains unattempted
                svc.mark_auto_fulltext_attempted(&feed.id, &article_id, 0);
            }
        }

        // 1. P1-1: With fetch_full_text=false, reader auto-fetch MUST make ZERO HTTP requests
        let opt_out = svc
            .fetch_article_full_text_auto_for_reader(0, target_id.clone(), 1)
            .await
            .unwrap();
        assert!(!opt_out.upgraded);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 2. Enable fetch_full_text=true -> keyset backfill MUST paginate past the 41 attempted items and upgrade #42!
        let enabled_feed = db
            .update_feed(
                feed.id.clone(),
                crate::models::UpdateFeedPatch {
                    fetch_full_text: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut budget = MAX_IMAGES_PER_FEED_REFRESH;
        let mut incomplete = false;
        let _ = svc
            .backfill_existing_feed_fulltext(
                &enabled_feed,
                AUTO_FULLTEXT_MAX_PER_REFRESH,
                &MediaJobKind::ManualFeed {
                    feed_id: feed.id.clone(),
                },
                &mut budget,
                &mut incomplete,
            )
            .await
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let upgraded = db.get_article(target_id).await.unwrap().unwrap();
        assert_eq!(upgraded.summary.content_revision, 2);
        assert!(upgraded.content_markdown.contains("第四十二篇存量文章"));
    }

    #[tokio::test]
    async fn auto_fulltext_for_reader_queues_autorss_images_so_pausing_feed_blocks_downloads() {
        use axum::{routing::get, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let queue = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), queue.clone(), None);

        let img_hits = Arc::new(AtomicUsize::new(0));
        let img_hits_clone = img_hits.clone();
        let hold_entered = Arc::new(AtomicUsize::new(0));
        let hold_all_entered = Arc::new(Notify::new());
        let hold_release = Arc::new(Notify::new());
        let he_c = hold_entered.clone();
        let hae_c = hold_all_entered.clone();
        let hr_c = hold_release.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let origin_for_post = origin.clone();

        let app = Router::new()
            .route(
                "/hold/{id}",
                get(move || {
                    let entered = he_c.clone();
                    let all = hae_c.clone();
                    let rel = hr_c.clone();
                    async move {
                        if entered.fetch_add(1, Ordering::SeqCst) + 1 >= 4 {
                            all.notify_waiters();
                        }
                        rel.notified().await;
                        (
                            [(axum::http::header::CONTENT_TYPE, "image/png")],
                            vec![0u8; 8],
                        )
                    }
                }),
            )
            .route(
                "/post-with-img",
                get(move || {
                    let o = origin_for_post.clone();
                    async move {
                        format!(
                            "<html><body><article><div class=\"post-content\"><p>这是一篇包含本地配图的自动全文补全文章，用来验证自动全文队列图片严格归属 AutoRss 权限控制。</p><img src=\"{o}/blocked-after-pause.png\" alt=\"demo\" /><p>第二段确保正文长度远大于原始摘要，从而成功升级到版本二并排队下载配图。</p></div></article></body></html>"
                        )
                    }
                }),
            )
            .route(
                "/blocked-after-pause.png",
                get(move || {
                    let h = img_hits_clone.clone();
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        (
                            [(axum::http::header::CONTENT_TYPE, "image/png")],
                            vec![0u8; 8],
                        )
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: format!("{origin}/feed.xml"),
                canonical_feed_url: format!("{origin}/feed.xml"),
                site_url: None,
                title: "Auto Image Guard".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: true,
            })
            .await
            .unwrap();

        let RssUpsertOutcome::Inserted { article_id, .. } = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed.id.clone(),
                    guid: "guid-img-guard".into(),
                    original_url: format!("{origin}/post-with-img"),
                    canonical_url: format!("{origin}/post-with-img"),
                    title: "配图权限测试".into(),
                    author: None,
                    site_name: Some("Auto Image Guard".into()),
                    published_at: None,
                    excerpt: "短摘要".into(),
                    content_markdown: "短摘要。".into(),
                    content_html: String::new(),
                    clipped_at: Utc::now().timestamp_millis(),
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap()
        else {
            panic!("expected insert");
        };

        // Occupy all 4 media worker permits BEFORE calling reader auto full-text so its AutoRss image stays queued
        for i in 0..4 {
            let clip = db
                .upsert_clip(crate::db::ClipOrigin::Browser, crate::models::ClipPayload {
                    url: format!("{origin}/hold-art/{i}"),
                    title: format!("Hold {i}"),
                    author: None,
                    site_name: None,
                    published_at: None,
                    excerpt: None,
                    content_markdown: "hold".into(),
                    content_html: None,
                    tags: None,
                    status: None,
                    source_type: Some("clip".into()),
                    images: None,
                    force_overwrite: None,
                })
                .await
                .unwrap();
            assert_eq!(
                queue.enqueue_clip(ImageJob {
                    expected_trash_generation: 0,
                    article_id: clip.article.summary.id,
                    expected_content_revision: 1,
                    urls: vec![format!("{origin}/hold/{i}")],
                    kind: MediaJobKind::Manual,
                }),
                EnqueueResult::Enqueued
            );
        }
        hold_all_entered.notified().await;

        let res = svc
            .fetch_article_full_text_auto_for_reader(0, article_id, 1)
            .await
            .unwrap();
        assert!(res.upgraded);
        assert_eq!(res.media_queued_count, 1);

        // Pause the feed BEFORE releasing media worker permits -> queued AutoRss image MUST send 0 HTTP requests!
        db.update_feed(
            feed.id,
            crate::models::UpdateFeedPatch {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        hold_release.notify_waiters();
        assert!(queue.wait_until_idle(Duration::from_secs(5)).await);

        assert_eq!(
            img_hits.load(Ordering::SeqCst),
            0,
            "Queued reader auto full-text image must obey AutoRss feed pause check and send 0 HTTP requests"
        );
    }

    #[tokio::test]
    async fn defuddle_worker_upgrades_falls_back_rejects_nav_dump_and_respects_rust_quality_gate() {
        use crate::defuddle::{DefuddleWorkerClient, DefuddleWorkerConfig, FullTextBackend};
        use axum::{routing::get, Router};

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let queue = MediaCacheQueue::new_allow_loopback_for_test(db.clone(), None);

        let nav_dump_html = r#"<!doctype html><html><head><title>Nav</title></head><body>
            <nav><a href="/1">Menu One</a> <a href="/2">Menu Two</a> <a href="/3">Menu Three</a>
            <a href="/4">Menu Four</a> <a href="/5">Menu Five</a> <a href="/6">Menu Six</a></nav>
            <footer><a href="/p">Privacy</a> <a href="/t">Terms</a></footer>
        </body></html>"#;

        let good_article_html = r#"<!doctype html><html><head><title>Article</title></head><body>
            <article class="post-content">
              <p>这是一篇用于测试降级逻辑的正文文章，包含足够长的段落文本确保 Rust 兜底抽取能够正常通过丰富度与质量校验。</p>
              <p>第二段补充更多说明，验证当 Defuddle Worker 拒绝或超时时，Rust 兜底可以无缝完成全文升级。</p>
            </article>
        </body></html>"#;

        let app = Router::new()
            .route(
                "/worker-ok",
                get(|| async {
                    (
                        [("content-type", "text/html; charset=utf-8")],
                        "<!doctype html><html><body><p>__WORKER_OK__</p></body></html>",
                    )
                }),
            )
            .route(
                "/worker-reject-good",
                get(move || async move {
                    (
                        [("content-type", "text/html; charset=utf-8")],
                        good_article_html,
                    )
                }),
            )
            .route(
                "/worker-reject-nav",
                get(move || async move {
                    (
                        [("content-type", "text/html; charset=utf-8")],
                        nav_dump_html,
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let fake_script = dir.path().join("rss-fake-worker.sh");
        std::fs::write(
            &fake_script,
            r#"#!/bin/sh
while IFS= read -r line; do
  req_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *"__WORKER_OK__"*)
      printf '{"id":%s,"ok":true,"markdown":"这是由 Fake Defuddle Worker 抽取出的完整长文内容，长度远超原摘要并且完全绕开 Rust 启发式规则，确保主链路生效。","imageUrls":[]}\n' "$req_id"
      ;;
    *)
      printf '{"id":%s,"ok":false,"markdown":"","imageUrls":[],"error":"defuddle_fallback_response"}\n' "$req_id"
      ;;
  esac
done
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_script, perms).unwrap();
        }

        let worker_client = DefuddleWorkerClient::new(
            None,
            DefuddleWorkerConfig {
                node_override: Some(std::path::PathBuf::from("/bin/sh")),
                script_override: Some(fake_script),
                request_timeout: Duration::from_secs(2),
                rust_idle_timeout: Duration::from_secs(5),
                skip_node_version_check: true,
                ..Default::default()
            },
        );
        let svc = RssService::new_with_backend_for_test(
            db.clone(),
            queue.clone(),
            None,
            FullTextBackend::DefuddleWithFallback(worker_client.clone()),
        );

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: Some(uuid::Uuid::new_v4().to_string()),
                url: format!("{origin}/feed.xml"),
                canonical_feed_url: format!("{origin}/feed.xml"),
                title: "Test Feed".into(),
                site_url: Some(origin.clone()),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: true,
            })
            .await
            .unwrap();

        let seed_article = |guid: &str, path: &str| {
            let db = db.clone();
            let feed_id = feed.id.clone();
            let url = format!("{origin}{path}");
            let guid = guid.to_string();
            async move {
                let RssUpsertOutcome::Inserted { article_id, .. } = db
                    .upsert_rss_item(
                        RssIngestArticle {
                            feed_id,
                            guid,
                            original_url: url.clone(),
                            canonical_url: url,
                            title: "Summary".into(),
                            author: None,
                            site_name: Some("Test".into()),
                            published_at: None,
                            excerpt: "短摘要".into(),
                            content_markdown: "短摘要".into(),
                            content_html: String::new(),
                            clipped_at: Utc::now().timestamp_millis(),
                            pending_image_urls: vec![],
                            referrer_url: None,
                            initial_pending_retry_at: 0,
                        },
                        false,
                    )
                    .await
                    .unwrap()
                else {
                    panic!("expected insert");
                };
                article_id
            }
        };

        // 1. Worker succeeds -> upgrades directly with Worker Markdown
        let art_ok = seed_article("g1", "/worker-ok").await;
        let res_ok = svc.fetch_article_full_text(0, art_ok, 1).await.unwrap();
        assert!(res_ok.upgraded);
        assert!(res_ok
            .article
            .content_markdown
            .contains("Fake Defuddle Worker"));

        // 2. Worker rejects -> seamlessly falls back to Rust extractor
        let art_fb = seed_article("g2", "/worker-reject-good").await;
        let res_fb = svc.fetch_article_full_text(0, art_fb, 1).await.unwrap();
        assert!(res_fb.upgraded);
        assert!(res_fb.article.content_markdown.contains("Rust 兜底抽取"));

        // 3. Worker rejects AND Rust raw <body> fallback detects nav dump -> fails without overwriting summary
        let art_nav = seed_article("g3", "/worker-reject-nav").await;
        let res_nav = svc.fetch_article_full_text(0, art_nav.clone(), 1).await;
        assert!(
            res_nav.is_err(),
            "nav dump should be rejected by Rust quality gate"
        );
        let kept = db.get_article(art_nav).await.unwrap().unwrap();
        assert_eq!(kept.content_markdown, "短摘要");
        assert_eq!(kept.summary.content_revision, 1);

        // 4. P1-1: Pure 12-item <ul><li><a> link-directory page (even with a 200-char <footer><p>
        // disclaimer that MarkdownConverter strips) MUST be rejected by Rust quality gate.
        let link_dir_items: String = (1..=12)
            .map(|i| format!(r#"<li><a href="/p/{i}">深入理解本地优先桌面阅读器与缓存架构设计第{i}篇专题文章</a></li>"#))
            .collect();
        let link_dir_html = format!(
            "<!doctype html><html><body><article><ul>{link_dir_items}</ul></article></body></html>"
        );
        assert!(
            extract_main_html_and_convert(&link_dir_html, "https://example.com/archive").is_err(),
            "pure <ul><li><a> link directory must be rejected"
        );
        let footer_disclaimer = "免责声明与版权信息：本站所有归档链接均来源于公开订阅，阅读器在正文抽取阶段会自动移除页脚区域，因此页脚文字绝不能被质量闸门计为有效正文段落。".repeat(3);
        let link_dir_with_footer = format!(
            "<!doctype html><html><body><ul>{link_dir_items}</ul><footer><p>{footer_disclaimer}</p></footer></body></html>"
        );
        assert!(
            extract_main_html_and_convert(
                &link_dir_with_footer,
                "https://example.com/archive-footer"
            )
            .is_err(),
            "link directory with long <footer> disclaimer must still be rejected"
        );
        // P1-1: Nested <div> inside <footer> MUST NOT be picked as a standalone article container
        let link_dir_with_footer_div = format!(
            "<!doctype html><html><body><ul>{link_dir_items}</ul><footer><div><p>{footer_disclaimer}</p></div></footer></body></html>"
        );
        assert!(
            extract_main_html_and_convert(
                &link_dir_with_footer_div,
                "https://example.com/archive-footer-div"
            )
            .is_err(),
            "link directory with <footer><div><p> disclaimer must not select footer div as article"
        );
        // P2-1(R4): Sibling <article> with huge <footer> disclaimer MUST NOT outscore real <article>
        let huge_footer =
            "免责声明页脚文本内容仅用于占位测试，不应计入候选容器正文评分。".repeat(80);
        let competing_articles = format!(
            r#"<!doctype html><html><body>
                <article><p>这是真正的高质量正文段落，内容完整清晰，讲述本地优先桌面阅读器如何兼顾极速搜索与温润排版，字数约三百字确保满足基础门槛。</p><p>第二段继续阐述设计细节，避免任何页脚或免责声明喧宾夺主抢走正文容器选择权。</p></article>
                <article><footer><p>{huge_footer}</p></footer></article>
            </body></html>"#
        );
        let extracted_competing =
            extract_main_html_and_convert(&competing_articles, "https://example.com/compete")
                .expect("real sibling article must win over footer-only sibling");
        assert!(extracted_competing
            .markdown
            .contains("真正的高质量正文段落"));
        assert!(!extracted_competing.markdown.contains("免责声明页脚文本"));

        // P2-1(R5): Sibling <article> with huge `<span class="comments">` INSIDE `<p>` must not
        // inflate p_text_len above a cleaner real <article>
        let huge_comments = "评论区噪音灌水文字不应被计入段落长度评分。".repeat(100);
        let competing_inner_comments = format!(
            r#"<!doctype html><html><body>
                <article><p>候选甲拥有三百字左右纯净完整的原创正文段落，详细讲解离线阅读器与本地索引设计原则，完全不含评论噪声与无关元素，理应胜出成为主正文。</p><p>候选甲第二段继续给出完整阐述，确保纯净有效字数稳定高于候选乙的有效正文部分，从而在竞争评分中脱颖而出。</p></article>
                <article><p>候选乙正文很短只有几十个字。<span class="comments">{huge_comments}</span></p></article>
            </body></html>"#
        );
        let extracted_inner = extract_main_html_and_convert(
            &competing_inner_comments,
            "https://example.com/compete-comments",
        )
        .expect("clean sibling article must win over inner-comments sibling");
        assert!(extracted_inner.markdown.contains("候选甲拥有三百字左右"));
        assert!(!extracted_inner.markdown.contains("候选乙正文很短"));

        // 5. P2-6: normalize_markdown_whitespace preserves blank lines inside 4-backtick fences containing 3-backtick lines
        let nested_fence = "````md\n```js\n\n\nconst a = 1;\n```\n\n\nend\n````";
        let normalized = normalize_markdown_whitespace(nested_fence, MAX_MARKDOWN_BYTES);
        assert_eq!(normalized, nested_fence);

        worker_client.shutdown().await;
    }

    #[test]
    fn rejected_unquoted_image_preserves_next_attribute() {
        for attr in ["src", "data-original", "srcset", "data-srcset"] {
            let page = format!("<img {attr}=data:image/svg+xml;base64,AAAA alt=diagram>");
            let out = preprocess_fulltext_html_inline_data_uris(&page).unwrap();
            assert_eq!(out.html, format!("<img {attr}=\"\" alt=diagram>"));
        }
    }

    #[test]
    fn metadata_and_literal_prose_do_not_authorize_fulltext_downloads() {
        let page = format!(
            r#"<head><meta property="og:image" content="https://cdn.site/cover.png"></head>
            <article><p>{}</p><p>![fake](https://cdn.site/prose.png)</p></article>"#,
            "这篇文章用纯文本示例解释如何编写图片链接。".repeat(10)
        );
        let output = extract_main_html_and_convert(&page, "https://blog.site/").unwrap();
        assert!(output.image_urls.is_empty());
        assert!(output.markdown.contains("prose.png"));
    }

    #[tokio::test]
    async fn real_images_survive_nested_fences_prose_and_escaped_alt() {
        let raw = format!(
            r#"<article><p>{}</p>
            <blockquote><ol><li><ul><li><pre><code class="language-md">![示例](https://cdn.site/example.png)</code></pre></li></ul></li></ol></blockquote>
            <p>Literal ![fake](https://cdn.site/prose.png) and ![later](https://cdn.site/later.png)</p>
            <img src="https://cdn.site/real.png">
            <ul><li><img alt="按下 ` 键" src="data:image/png;base64,{}"></li></ul>
            <table><tr><td>例图<img alt="结尾\" src="data:image/png;base64,{}"></td></tr></table>
            <img src="https://cdn.site/later.png"></article>"#,
            "正文中通过独立的图片和示例讲解代码格式。".repeat(12),
            png_fixture(8, 9),
            png_fixture(9, 10)
        );
        let page = preprocess_fulltext_html_inline_data_uris(&raw).unwrap();
        let converted = extract_main_html_and_convert(&page.html, "https://blog.site").unwrap();
        let result = finalize_fulltext(converted, page.inline_prefix.clone(), page.inline_payloads)
            .await
            .unwrap();
        assert!(result.markdown.contains("example.png") && result.markdown.contains("prose.png"));
        assert!(!result.markdown.contains(&page.inline_prefix));
        assert_eq!(
            result.candidates.remote_urls,
            ["https://cdn.site/real.png", "https://cdn.site/later.png"]
        );
        assert_eq!(result.candidates.inline.len(), 2, "{}", result.markdown);
        assert_eq!(
            result.candidates.ordered_urls[0],
            "https://cdn.site/real.png"
        );
        for image in result.candidates.inline {
            assert!(result.markdown.contains(&image.media.original_url));
        }
    }

    #[test]
    fn list_fences_and_code_spans_never_authorize_markdown_targets() {
        let md = "> 1. - ```md\n>     ![code](https://cdn.site/inside)\n>     ```\n- ~~~\n![x](https://cdn.site/tilde)\n  ~~~\n``code ` ![x](https://cdn.site/span)``\n![按下 ` 键](<https://cdn.site/real>)";
        let slots = ImageSlots::fresh();
        let result = expand_image_slots(
            md,
            &slots,
            "nonce",
            &HashMap::new(),
            &mut InlineBudget::default(),
        )
        .unwrap();
        assert_eq!(md, result.markdown);
        assert!(result.candidates.remote_urls.is_empty());
    }

    async fn fulltext_slots_fixture(body: &str) -> MaterializedFullText {
        let raw = format!(
            "<article><p>{}</p>{body}</article>",
            "图文教程需要完整的正文和真实图片。".repeat(16)
        );
        let prep = preprocess_fulltext_html_inline_data_uris(&raw).unwrap();
        let converted = extract_main_html_and_convert(&prep.html, "https://blog.site/").unwrap();
        let prefix = converted.slots.prefix.clone();
        let result = finalize_fulltext(converted, prep.inline_prefix.clone(), prep.inline_payloads)
            .await
            .unwrap();
        assert!(!result.markdown.contains(&prefix));
        assert!(!result.markdown.contains(&prep.inline_prefix));
        result
    }

    #[tokio::test]
    async fn mixed_link_labels_expand_inline_and_remote_slots() {
        let result = fulltext_slots_fixture(&format!(
            r#"<a href="/detail">查看图示 <img src="data:image/png;base64,{}"></a>
            <a href="/detail">查看图示 <img alt="照片" src="https://cdn.site/pic.png"></a>"#,
            png_fixture(20, 18)
        ))
        .await;
        assert_eq!(result.candidates.inline.len(), 1);
        assert_eq!(result.candidates.remote_urls, ["https://cdn.site/pic.png"]);
        assert!(
            result
                .markdown
                .contains("[查看图示 ![](<https://kuu-inline.invalid/sha256/"),
            "{}",
            result.markdown
        );
        assert!(result
            .markdown
            .contains("[查看图示 ![照片](<https://cdn.site/pic.png>)](https://blog.site/detail)"));
    }

    #[tokio::test]
    async fn discarded_column_cannot_authorize_same_url_in_prose() {
        let result = fulltext_slots_fixture(&format!(
            r#"<p>![demo](https://cdn.site/x.png)</p><table><tr>{}<td><img src="https://cdn.site/x.png"></td></tr></table>"#,
            "<td>keep</td>".repeat(64)
        )).await;
        assert!(result.markdown.contains("![demo](https://cdn.site/x.png)"));
        assert!(result.candidates.ordered_urls.is_empty());
    }

    #[tokio::test]
    async fn unclosed_markdown_never_swallows_real_image_slot() {
        let result = fulltext_slots_fixture(
            r#"<p>![](&lt;https://broken.example/a<img src="https://cdn.site/real.png"></p>"#,
        )
        .await;
        assert!(
            result
                .markdown
                .contains("![](<https://broken.example/a![](<https://cdn.site/real.png>)"),
            "{}",
            result.markdown
        );
        assert_eq!(result.candidates.remote_urls, ["https://cdn.site/real.png"]);
    }

    #[tokio::test]
    async fn lazy_aliases_keep_real_images_over_inline_placeholders() {
        let png = png_fixture(1, 1);
        let result = fulltext_slots_fixture(&format!(
            r#"<img data-url="data:image/png;base64,{png}" src="/a.png">
            <img data-echo="/b.png" src="data:image/png;base64,{png}">
            <img data-lazy-srcset="data:image/png;base64,{png} 2x, /c.png 1x">
            <picture><source data-lazy-srcset="/d.png 1x"><img src="data:image/png;base64,{png}"></picture>
            <img data-url="data:image/png;base64,{}">
            <img data-echo="data:image/png;base64,{}">
            <img data-lazy-srcset="data:image/png;base64,{} 1x">"#,
            png_fixture(11,11),png_fixture(12,12),png_fixture(13,13)
        )).await;
        assert_eq!(
            result.candidates.remote_urls,
            [
                "https://blog.site/a.png",
                "https://blog.site/b.png",
                "https://blog.site/c.png",
                "https://blog.site/d.png"
            ]
        );
        assert_eq!(result.candidates.inline.len(), 3);
        assert!(!result.markdown.contains("base64"));
    }

    #[test]
    fn chinese_prompt_needs_structure_not_sentence_suffix() {
        for text in [
            "明天我会继续阅读。",
            "我打算阅读全文",
            "欢迎大家查看原文。",
            "想阅读更多",
        ] {
            assert!(!has_summary_prompt(text));
        }
        for text in [
            "正文…阅读更多",
            "正文\n继续阅读",
            "正文[阅读全文](https://blog.site/full)",
            "查看原文",
        ] {
            assert!(has_summary_prompt(text));
        }
    }

    #[tokio::test]
    async fn remote_404_notifies_promoted_cover_before_slow_c_and_again_after_batch() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (sent, mut events) = tokio::sync::mpsc::unbounded_channel();
        let queue = MediaCacheQueue::notifying_queue_for_test(
            db.clone(),
            Arc::new(move |id, _| {
                sent.send(id.to_owned()).unwrap();
            }),
        );
        let svc = RssService::new_allow_loopback_for_test(db.clone(), queue.clone(), None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let xml = format!(
            r#"<rss version="2.0"><channel><title>Cover order</title><link>{base}/</link>
            <item><guid>ranked</guid><title>Ranked</title><link>{base}/article</link>
            <description>Stub</description></item></channel></rss>"#
        );
        let page = format!(
            r#"<article><p>{}</p><img src="/a.png">
            <img src="data:image/png;base64,{}"><img src="/c.png"></article>"#,
            "The full article includes three different pictures in document order. ".repeat(10),
            png_fixture(18, 16)
        );
        let third = decode_base64_bounded(&png_fixture(23, 30), MAX_IMAGE_BYTES).unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let gate = release.clone();
        let app = axum::Router::new()
            .route("/feed", axum::routing::get(move || async move { xml }))
            .route("/article", axum::routing::get(move || async move { page }))
            .route(
                "/a.png",
                axum::routing::get(|| async { axum::http::StatusCode::NOT_FOUND }),
            )
            .route(
                "/c.png",
                axum::routing::get(move || async move {
                    signal.notify_one();
                    gate.notified().await;
                    third
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let feed = svc
            .add_feed(AddFeedInput {
                url: format!("{base}/feed"),
                folder: None,
                fetch_interval_min: None,
                fetch_full_text: Some(true),
            })
            .await
            .unwrap()
            .feed;
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        let id = db
            .list_articles(crate::models::ArticleListQuery {
                feed_id: Some(feed.id),
                ..Default::default()
            })
            .await
            .unwrap()
            .items[0]
            .id
            .clone();
        let first = db.get_article(id.clone()).await.unwrap().unwrap();
        assert_eq!(first.media_map.len(), 1);
        let inline = first.media_map.values().next().unwrap();
        assert!(is_kuu_inline_url(&inline.original_url));
        assert_eq!(first.summary.lead_image_hash.as_ref(), Some(&inline.sha256));
        assert_eq!(events.try_recv().unwrap(), id);
        assert!(events.try_recv().is_err());
        release.notify_one();
        assert!(queue.wait_until_idle(Duration::from_secs(5)).await);
        assert_eq!(events.try_recv().unwrap(), id);
        assert!(events.try_recv().is_err());
        let last = db.get_article(id).await.unwrap().unwrap();
        assert!(last.media_map.contains_key(&format!("{base}/c.png")));
        assert_eq!(last.summary.lead_image_hash.as_ref(), Some(&inline.sha256));
    }

    #[tokio::test]
    async fn rss_summary_filters_invalid_before_budget_and_queue_matches_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (queue, _clip, mut rss) = MediaCacheQueue::new_with_channels_for_test(8, 8);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), queue, None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let imgs = (0..34)
            .map(|n| format!(
                "<img src='https://bad.invalid./{n}'><img src='https://cdn.site/{n}'><img src='https://cdn.site/{n}'>"
            ))
            .collect::<String>();
        let xml = format!(
            r#"<rss version="2.0"><channel><title>Examples</title><link>http://{addr}</link>
            <item><guid>summary</guid><title>Budget</title><link>http://{addr}/story</link>
            <description><![CDATA[<p>Intro</p>{imgs}]]></description></item></channel></rss>"#
        );
        tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route("/feed", axum::routing::get(move || async move { xml })),
            )
            .await
            .unwrap();
        });
        let feed = svc
            .add_feed(AddFeedInput {
                url: format!("http://{addr}/feed"),
                folder: None,
                fetch_interval_min: None,
                fetch_full_text: Some(false),
            })
            .await
            .unwrap()
            .feed;
        let expected = (0..30)
            .map(|n| format!("https://cdn.site/{n}"))
            .collect::<Vec<_>>();
        assert_eq!(rss.try_recv().unwrap().job.urls, expected);
        let pending = db
            .list_pending_media_for_backfill(Some(feed.id), true, i64::MAX, 50)
            .await
            .unwrap();
        assert_eq!(
            pending
                .into_iter()
                .map(|p| p.original_url)
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[tokio::test]
    async fn large_fulltext_html_with_inline_base64_images_caches_raster_and_strips_svg() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (mq, mut clip_rx, _rss_rx) = MediaCacheQueue::new_with_channels_for_test(8, 8);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), mq, None);

        // Build a valid PNG image (~200 bytes) + pad an oversized SVG data URI (> 4.2 MiB total HTML
        // if unstripped) so raw HTML exceeds MAX_FULLTEXT_HTML_BYTES (4 MiB) before preprocessing!
        let mut png_cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(24, 16))
            .write_to(&mut png_cursor, image::ImageFormat::Png)
            .unwrap();
        let png_b64 = simple_base64_encode(&png_cursor.into_inner());
        let huge_svg_b64 = "A".repeat(4_500_000);
        let style_png_b64 = "B".repeat(200_000);
        let body_prose = "这是一篇包含内联图片与超大内嵌资源的技术长文，用于验证全文预处理先提取并去重内联光栅图、剥离超大 SVG 与样式内嵌数据，最后将正文配图原子写入本地媒体库。".repeat(8);

        let full_html = format!(
            r#"<!doctype html><html><head><style>.bg{{background:url(data:image/png;base64,{style_png_b64})}}</style></head><body>
            <article>
              <h1>Inline Image Full Text Test</h1>
              <p>{body_prose}</p>
              <p><img alt="Chart 1" src="data:image/png;base64,{png_b64}" /></p>
              <p><img alt="Chart 1 Duplicate" src="data:image/png;base64,{png_b64}" /></p>
              <p><img alt="Unsafe SVG" src="data:image/svg+xml;base64,{huge_svg_b64}" /></p>
              <p><img alt="Bad Base64" src="data:image/png;base64,!!!not-valid-base64!!!" /></p>
              <ul><li><pre><code class="language-md">![示例](https://cdn.site/example.png)</code></pre></li></ul>
              <p>示例正文 ![fake](https://cdn.site/prose.png)</p>
              <p>![demo](https://cdn.site/x.png)</p>
              <table><tr>{}<td><img src="https://cdn.site/x.png"></td></tr></table>
              <p>![](&lt;https://broken.example/a<img alt="Remote Pic" src="https://cdn.site/real.png" /></p>
            </article></body></html>"#,
            "<td>ok</td>".repeat(64)
        );
        assert!(
            full_html.len() > MAX_FULLTEXT_HTML_BYTES,
            "Fixture must exceed 4 MiB before preprocessing"
        );

        let html_for_srv = full_html.clone();
        let app = axum::Router::new().route(
            "/inline-post",
            axum::routing::get(move || {
                let h = html_for_srv.clone();
                async move {
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "text/html; charset=utf-8")],
                        h,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let feed = db
            .create_feed(NewFeedRecord {
                id: None,
                url: format!("http://{addr}/feed.xml"),
                canonical_feed_url: format!("http://{addr}/feed.xml"),
                title: "Inline Feed".into(),
                site_url: Some(format!("http://{addr}")),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: true,
            })
            .await
            .unwrap()
            .0;

        let RssUpsertOutcome::Inserted { article_id, .. } = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed.id.clone(),
                    guid: "inline-1".into(),
                    original_url: format!("http://{addr}/inline-post"),
                    canonical_url: format!("http://{addr}/inline-post"),
                    title: "Inline Image Full Text Test".into(),
                    author: None,
                    site_name: Some("Inline Feed".into()),
                    published_at: None,
                    clipped_at: Utc::now().timestamp_millis(),
                    excerpt: "短摘要".into(),
                    content_markdown: "短摘要".into(),
                    content_html: String::new(),
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap()
        else {
            panic!("expected insert");
        };

        let res = svc
            .fetch_article_full_text(0, article_id.clone(), 1)
            .await
            .unwrap();
        assert!(res.upgraded, "Large inline-image HTML must upgrade cleanly");
        assert_eq!(res.article.summary.content_revision, 2);
        assert!(res.article.content_markdown.contains("原子写入本地媒体库"));
        assert!(
            res.article
                .content_markdown
                .contains(&format!("https://{KUU_INLINE_MEDIA_HOST}/sha256/")),
            "Surviving inline PNG must be rewritten to content-addressed kuu-inline URL"
        );
        assert!(
            !res.article.content_markdown.contains("not-valid-base64"),
            "Invalid inline base64 image must be stripped cleanly"
        );
        for (url, asset) in &res.article.media_map {
            assert_eq!(
                url,
                &format!("https://{KUU_INLINE_MEDIA_HOST}/sha256/{}", asset.sha256)
            );
        }

        // Deduplicated inline PNG must be atomically attached to article.media_map immediately!
        assert_eq!(
            res.article.media_map.len(),
            1,
            "Duplicate inline PNGs must deduplicate to 1 cached media_map entry"
        );
        let (orig_url, media_ref) = res.article.media_map.iter().next().unwrap();
        assert_eq!(
            res.article
                .content_markdown
                .matches(orig_url.as_str())
                .count(),
            2
        );
        assert_eq!(
            res.article
                .content_markdown
                .matches(KUU_INLINE_MEDIA_HOST)
                .count(),
            2
        );
        assert!(orig_url.starts_with(&format!("https://{KUU_INLINE_MEDIA_HOST}/sha256/")));
        assert!(media_ref
            .preview_url
            .starts_with("kuu-media://localhost/preview/"));

        // Only the real remote image should be queued; kuu-inline.invalid must NEVER be queued!
        assert_eq!(res.media_queued_count, 1);
        let job = clip_rx.try_recv().unwrap().job.clone();
        let pending = db
            .list_pending_media_for_backfill(Some(feed.id), true, i64::MAX, 30)
            .await
            .unwrap();
        assert_eq!(job.urls, vec!["https://cdn.site/real.png"]);
        assert_eq!(
            job.urls,
            pending
                .into_iter()
                .map(|item| item.original_url)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            res.article.summary.lead_image_hash.as_deref(),
            orig_url.rsplit('/').next()
        );
    }

    fn png_fixture(w: u32, h: u32) -> String {
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(w, h))
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        simple_base64_encode(&cursor.into_inner())
    }

    #[test]
    fn image_preprocessor_preserves_html_context_and_srcset_descriptors() {
        let data = "data:image/png;base64,QUJD";
        let remote = format!("https://cdn.site/a?q={data}");
        let mut untouched = format!(
            r#"<!-- <script> --><p>"{data}"</p><img alt="{data}" src="{remote}"><div src="{data}">"#
        );
        for tag in [
            "pre", "code", "script", "style", "title", "textarea", "noscript",
        ] {
            untouched.push_str(&format!(r#"<{tag}><img src="{data}"></{tag}>"#));
        }
        let html = format!(
            r#"{untouched}<SOURCE srcset="{data} 1x, {remote} 2x"><img data-srcset="a.jpg 400w, {data} 800w" data-original='{data}' src={data}>"#
        );
        let result = preprocess_fulltext_html_inline_data_uris(&html).unwrap();
        assert_eq!(result.inline_payloads.len(), 1);
        let token = result.inline_payloads.keys().next().unwrap();
        assert_eq!(
            result.html,
            format!(
                r#"{untouched}<SOURCE srcset="{token} 1x, {remote} 2x"><img data-srcset="a.jpg 400w, {token} 800w" data-original='{token}' src={token}>"#
            )
        );
    }

    #[test]
    fn rejected_srcset_image_does_not_leave_descriptor_as_a_url() {
        let html = r#"<img srcset="data:image/svg+xml;base64,AAAA 2x, https://cdn.site/a.jpg 1x">"#;
        let result = preprocess_fulltext_html_inline_data_uris(html).unwrap();
        assert_eq!(result.html, r#"<img srcset=" https://cdn.site/a.jpg 1x">"#);
        assert!(result.inline_payloads.is_empty());
    }

    #[test]
    fn exact_five_mib_base64_with_padding_is_accepted() {
        let mut png = decode_base64_bounded(&png_fixture(4, 4), MAX_IMAGE_BYTES).unwrap();
        png.resize(MAX_IMAGE_BYTES, 0);
        let encoded = simple_base64_encode(&png);
        assert!(encoded.ends_with('='));
        let result = preprocess_fulltext_html_inline_data_uris(&format!(
            r#"<img src="data:image/png;base64,{encoded}">"#
        ))
        .unwrap();
        let raw = decode_base64_bounded(
            result.inline_payloads.values().next().unwrap(),
            MAX_IMAGE_BYTES,
        )
        .unwrap();
        assert_eq!(raw.len(), 5_242_880);
        assert!(prepare_inline_image(&raw, &mut InlineBudget::default()).is_ok());
        assert!(decode_base64_bounded(&encoded, MAX_IMAGE_BYTES - 1).is_err());
        assert_eq!(decode_base64_bounded("AQ==", 1).unwrap(), [1]);
    }

    #[test]
    fn markdown_stress_removes_all_failures_but_skips_code_and_text() {
        let prefix = "https://kuu-inline.invalid/nonce/";
        let mut payloads = HashMap::new();
        let mut slots = ImageSlots::fresh();
        let prose = "![".repeat(100_000) + &"![alt](".repeat(100_000);
        let mut input = prose.clone();
        for i in 0..64 {
            let token = format!("{prefix}{i}");
            input += &slots.insert("alt", token.clone());
            payloads.insert(token, "!!!".into());
        }
        let protected =
            "\n`![alt](https://cdn.site/f.png)`\n~~~md\n![alt](https://cdn.site/f.png)\n~~~";
        input += protected;
        let result = expand_image_slots(
            &input,
            &slots,
            prefix,
            &payloads,
            &mut InlineBudget::default(),
        )
        .unwrap();
        assert_eq!(result.markdown, prose + protected);
        assert!(result.candidates.ordered_urls.is_empty());
    }

    #[test]
    fn truncated_nonce_utf8_and_rust_image_tokens_are_atomic() {
        let mut slots = ImageSlots::fresh();
        let marker = slots.insert("图", "https://cdn.site/a".into());
        let raw = format!("正文 {marker}图");
        for n in 1..marker.len() {
            assert_eq!(slots.bounded(&raw, "正文 ".len() + n), "正文 ");
        }
        for end in [slots.prefix.clone(), format!("{}图", slots.prefix)] {
            assert!(expand_image_slots(
                &end,
                &slots,
                "inline",
                &HashMap::new(),
                &mut InlineBudget::default()
            )
            .is_err());
        }
        let url = "https://cdn.site/图.jpg";
        let token = format_md_image("图", url);
        let mut conv = MarkdownConverter::new(None, false, token.len() - 1);
        conv.push_image("图", url.into());
        assert!(conv.out.is_empty() && conv.image_urls.is_empty());
        conv.max_output_bytes += 1;
        conv.push_image("图", url.into());
        assert_eq!(conv.out, token);
    }

    #[test]
    fn image_work_budget_charges_attempts_pixels_and_output_after_raw_dedup() {
        let a = png_fixture(8, 8);
        let b = png_fixture(9, 8);
        let spaced = format!("{} \n{}", &a[..8], &a[8..]);
        let prefix = "https://kuu-inline.invalid/test/";
        let payloads = HashMap::from([
            (format!("{prefix}1"), a),
            (format!("{prefix}2"), spaced),
            (format!("{prefix}3"), b),
        ]);
        let mut slots = ImageSlots::fresh();
        let md = (1..=3)
            .map(|id| slots.insert("", format!("{prefix}{id}")))
            .collect::<String>();
        let run = |budget: &mut InlineBudget| {
            expand_image_slots(&md, &slots, prefix, &payloads, budget).unwrap()
        };
        let mut budget = InlineBudget {
            pixels: 64,
            ..Default::default()
        };
        let result = run(&mut budget);
        assert_eq!(result.candidates.inline.len(), 1);
        assert_eq!(result.markdown.matches("/sha256/").count(), 2);
        assert_eq!(budget.attempts, MAX_IMAGES_PER_ARTICLE - 2);
        assert_eq!(budget.pixels, 0);
        let mut budget = InlineBudget {
            attempts: 1,
            ..Default::default()
        };
        assert_eq!(run(&mut budget).markdown.matches("/sha256/").count(), 2);
        assert_eq!(budget.attempts, 0);
        let mut budget = InlineBudget {
            output_bytes: 1,
            ..Default::default()
        };
        assert!(run(&mut budget).markdown.is_empty());
    }

    #[test]
    fn repeated_inline_at_markdown_limit_never_grows_or_leaves_mappings() {
        let html = preprocess_fulltext_html_inline_data_uris(&format!(
            "<img src='data:image/png;base64,{}'>",
            png_fixture(16, 16)
        ))
        .unwrap();
        let token = html.inline_payloads.keys().next().unwrap();
        let mut slots = ImageSlots::fresh();
        let images = (0..200)
            .map(|_| slots.insert("test", token.clone()))
            .collect::<String>();
        let md =
            "a".repeat(MAX_MARKDOWN_BYTES - format_md_image("test", token).len() * 200) + &images;
        let run = |text: &str| {
            expand_image_slots(
                text,
                &slots,
                &html.inline_prefix,
                &html.inline_payloads,
                &mut InlineBudget::default(),
            )
        };
        let result = run(&md).unwrap();
        assert_eq!(result.markdown.len(), MAX_MARKDOWN_BYTES);
        assert_eq!(result.candidates.inline.len(), 1);
        assert_eq!(result.markdown.matches("/sha256/").count(), 200);
        let overflow = run(&(md + "图")).unwrap();
        assert_eq!(overflow.markdown.matches("/sha256/").count(), 199);
        assert!(overflow.markdown.ends_with("图") && overflow.markdown.len() <= MAX_MARKDOWN_BYTES);
        assert!(!overflow.markdown.contains(&slots.prefix));
    }

    #[test]
    fn document_order_caps_mixed_candidates_and_preserves_cover() {
        let html = preprocess_fulltext_html_inline_data_uris(&format!(
            "<img src='data:image/png;base64,{}'>",
            png_fixture(16, 16)
        ))
        .unwrap();
        let mut slots = ImageSlots::fresh();
        let inline = slots.insert("x", html.inline_payloads.keys().next().unwrap().clone());
        let invalid = slots.insert("", "https://bad.invalid./x".into());
        let mut remote = |i| slots.insert("", format!("https://cdn.site/{i}(1).jpg"));
        let first = remote(0);
        let second = remote(0);
        let rest = (1..35).map(remote).collect::<String>();
        let run = |md: String| {
            expand_image_slots(
                &md,
                &slots,
                &html.inline_prefix,
                &html.inline_payloads,
                &mut InlineBudget::default(),
            )
            .unwrap()
        };
        let result = run(format!("{invalid}{first}{second}{inline}{rest}"));
        assert_eq!(result.candidates.remote_urls.len(), 29);
        assert_eq!(
            result.candidates.remote_urls[28],
            "https://cdn.site/28(1).jpg"
        );
        assert_eq!(result.candidates.inline.len(), 1);
        assert_eq!(
            result.candidates.ordered_urls[0],
            "https://cdn.site/0(1).jpg"
        );
        let result = run(format!("{rest}{inline}"));
        assert_eq!(result.candidates.remote_urls.len(), 30);
        assert!(result.candidates.inline.is_empty());
        assert!(!result.markdown.contains(&html.inline_prefix));
        assert!(is_kuu_inline_url(
            &run(format!("{inline}{rest}")).candidates.ordered_urls[0]
        ));
    }

    #[test]
    fn discovery_accepts_five_mib_but_never_inherits_fulltext_limits() {
        let link = r#"<link rel="alternate" type="application/rss+xml" href="/feed.xml">"#;
        let mut html = format!(
            "{link}<!--{}-->",
            "x".repeat(MAX_HTTP_BODY_BYTES - link.len() - 7)
        );
        let decoded = decode_html_bytes(html.as_bytes(), None, MAX_HTTP_BODY_BYTES).unwrap();
        assert_eq!(decoded.len(), MAX_HTTP_BODY_BYTES);
        assert_eq!(
            discover_feed_links_from_html(&decoded, "https://blog.site").unwrap(),
            vec!["https://blog.site/feed.xml"]
        );
        html.push('x');
        assert!(discover_feed_links_from_html(&html, "https://blog.site").is_err());
        assert!(decode_html_bytes(html.as_bytes(), None, MAX_HTTP_BODY_BYTES).is_err());
    }

    #[tokio::test]
    async fn manual_and_auto_enforce_raw_and_post_strip_limits() {
        let raw = MAX_FULLTEXT_RAW_HTML_BYTES;
        let clean = MAX_FULLTEXT_HTML_BYTES;
        let discovery = MAX_HTTP_BODY_BYTES;
        assert!(decode_html_bytes(&vec![b'a'; raw + 1], None, raw).is_err());
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (queue, _clip, _rss) = MediaCacheQueue::new_with_channels_for_test(4, 4);
        let svc = RssService::new_allow_loopback_for_test(db.clone(), queue, None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        async fn page(
            axum::extract::Path((size, post, _)): axum::extract::Path<(usize, usize, String)>,
        ) -> String {
            let prose =
                "A substantially richer article about image decoding and independent limits. "
                    .repeat(8);
            let body = format!("<article><p>{prose}</p><img src=''></article><!---->");
            let padded = body.replace(
                "<!---->",
                &format!("<!--{}-->", "x".repeat(post - body.len())),
            );
            let header = "data:image/svg+xml;base64,";
            let payload = "A".repeat(size - post - header.len());
            padded.replace("src=''", &format!("src='{header}{payload}'"))
        }
        let app = axum::Router::new().route("/{size}/{post}/{kind}", axum::routing::get(page));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let feed = db
            .create_feed(NewFeedRecord {
                id: None,
                url: format!("http://{addr}/rss"),
                canonical_feed_url: format!("http://{addr}/rss"),
                title: "Limits".into(),
                site_url: None,
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: true,
            })
            .await
            .unwrap()
            .0;
        for (size, post, allowed) in [
            (discovery + 1, 1024, true),
            (raw, clean, true),
            (raw + 1, 1024, false),
            (raw, clean + 1, false),
        ] {
            for auto in [true, false] {
                let url = format!("http://{addr}/{size}/{post}/{auto}");
                let RssUpsertOutcome::Inserted { article_id, .. } = db
                    .upsert_rss_item(
                        RssIngestArticle {
                            feed_id: feed.id.clone(),
                            guid: url.clone(),
                            original_url: url.clone(),
                            canonical_url: url.clone(),
                            title: "limits".into(),
                            author: None,
                            site_name: None,
                            published_at: None,
                            clipped_at: 0,
                            excerpt: "stub".into(),
                            content_markdown: "stub".into(),
                            content_html: String::new(),
                            pending_image_urls: vec![],
                            referrer_url: None,
                            initial_pending_retry_at: 0,
                        },
                        false,
                    )
                    .await
                    .unwrap()
                else {
                    panic!("insert")
                };
                if auto {
                    let res = svc
                        .fetch_article_full_text_auto_resolve(0, feed.id.clone(), article_id, 1)
                        .await;
                    if allowed {
                        assert!(matches!(res, Ok(Some((2, _)))), "{res:?}");
                    } else {
                        assert!(matches!(res, Err(AutoFullTextError::Fallbackable(_))));
                    }
                } else {
                    let res = svc.fetch_article_full_text(0, article_id, 1).await;
                    if allowed {
                        assert!(res.unwrap().upgraded);
                    } else {
                        assert!(res.is_err());
                    }
                }
            }
        }
    }

    #[test]
    fn summary_detection_requires_evidence_over_length_or_natural_ellipsis() {
        let make_entry = |md: &str, has_content_body: bool| ParsedEntryItem {
            guid: "g".into(),
            original_url: "https://example.com/p".into(),
            canonical_url: "https://example.com/p".into(),
            title: "T".into(),
            author: None,
            site_name: None,
            published_at: None,
            clipped_at: 0,
            excerpt: String::new(),
            content_markdown: md.into(),
            content_html: String::new(),
            image_urls: Vec::new(),
            has_content_body,
        };

        // 1. CaiCai-style: 60% empty `<content:encoded>`, 40% short `<content:encoded>` (~200 chars)
        let mut caicai = Vec::new();
        for i in 0..10 {
            let text =
                "Short product blog summary paragraph describing design judgment. ".repeat(3);
            caicai.push(make_entry(&text, i >= 6));
        }
        assert!(!looks_like_summary_only_feed(&caicai));

        // A medium-length Atom summary without explicit truncation is inconclusive.
        let bojie_intro = "这是一段大约七百字左右的文章引言，介绍大模型推理与系统设计的背景问题，随后在原文页展开详细实验与数据。".repeat(15);
        let bojie: Vec<_> = (0..10).map(|_| make_entry(&bojie_intro, false)).collect();
        assert!(!looks_like_summary_only_feed(&bojie));

        // 3. Simon Willison-style linkblog: `<summary>`-only, median ~950 chars, long tail > 3000 chars
        let mut simon = Vec::new();
        for i in 0..10 {
            let text = if i >= 8 {
                "Long technical deep dive essay on SQLite and LLMs. ".repeat(80)
            } else {
                "Detailed link commentary with code snippet and analysis. ".repeat(18)
            };
            simon.push(make_entry(&text, false));
        }
        assert!(!looks_like_summary_only_feed(&simon));

        // 4. Microblog with explicit `<content:encoded>` on 100% of items stays false
        let micro: Vec<_> = (0..10)
            .map(|_| make_entry("Just a short complete note without truncation.", true))
            .collect();
        assert!(!looks_like_summary_only_feed(&micro));
        for body in [false, true] {
            for text in [
                "I wonder…",
                "I should read more.",
                "明天我会继续阅读。",
                "读者可以查看原文",
                "这篇文章值得阅读全文。",
                "I love to continue reading.",
                "A thread more",
                "I will read the rest.",
                "Well...",
                "A short complete post.",
                "[A link](https://blog.site/) commentary.",
            ] {
                assert!(!looks_like_summary_only_feed(&vec![
                    make_entry(text, body);
                    8
                ]));
            }
            for text in [
                "Intro… READ MORE",
                "Intro\nContinue reading",
                "Intro [Read more](https://blog.site/full)",
                "开头…阅读更多",
                "正文\n阅读全文",
                "正文 [阅读全文](https://blog.site/full)",
                "Short [...]",
            ] {
                assert!(
                    looks_like_summary_only_feed(&vec![make_entry(text, body); 6]),
                    "{text}"
                );
            }
        }
        let mut mixed = vec![make_entry("Intro… READ MORE", true); 4];
        mixed[0] = make_entry("Done.", true);
        assert!(looks_like_summary_only_feed(&mixed));
        mixed[1] = make_entry("Done.", true);
        assert!(!looks_like_summary_only_feed(&mixed));
        assert!(!looks_like_summary_only_feed(&[make_entry(
            "Read more",
            false
        )]));
        assert!(!looks_like_summary_only_feed(&vec![
            make_entry("T", false);
            2
        ]));
        assert!(looks_like_summary_only_feed(&vec![
            make_entry("T", false);
            8
        ]));
    }
}
