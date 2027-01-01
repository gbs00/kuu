#[cfg(any(test, debug_assertions))]
use crate::media::generate_synthetic_stress_image;
#[cfg(any(test, debug_assertions))]
use crate::models::{FtsBenchResult, StressSeedResult, WriteBurstResult};
use crate::media::{
    gc_unreferenced_media_files, sanitize_image_candidate_urls,
    CachedMedia, FullTextMedia, MediaJobKind, StagedMedia, MAX_CLIP_IMAGES_PER_ARTICLE,
    MAX_IMAGES_PER_ARTICLE,
};
use crate::models::{
    validate_article_status, validate_highlight_color, validate_source_type, ArticleCursor,
    ArticleDetail, ArticleListPage, ArticleListQuery, ArticleMediaResponse, ArticleSummary,
    ClipPayload, ClipResponse, CreateHighlightInput, FeedItem, HighlightItem,
    HighlightListPage, HighlightListQuery, MediaAssetRef, ReaderSettings, RssStats,
    UpdateArticlePatch, UpdateFeedPatch, UpdateHighlightInput,
};
use crate::tokenizer::{
    build_fts_match_query, escape_like_pattern, needs_single_cjk_substring_fallback,
    tokenize_to_index_string,
};
use crate::url_norm::{canonicalize_url, estimate_reading_stats};
use chrono::Utc;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc as tokio_mpsc, oneshot, Semaphore};
use uuid::Uuid;

const WRITER_QUEUE_CAPACITY: usize = 128;
const MAX_CONCURRENT_READERS: usize = 4;
pub const MAX_MEDIA_RETRY_ATTEMPTS: i64 = 6;
const MAX_MEDIA_BACKOFF_MS: i64 = 24 * 60 * 60 * 1000; // 24 hours

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    Eligible,
    ArticleUnavailable,
    StaleGeneration,
    FeedUnavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaDownloadEligibility {
    Proceed,
    Skip,
    AbortStaleRevision,
}

#[derive(Debug, Clone)]
pub struct PendingMediaRecord {
    pub trash_generation: i64,
    pub article_id: String,
    pub content_revision: i64,
    pub original_url: String,
    #[allow(dead_code)]
    pub referrer_url: Option<String>,
}

#[cfg(test)]
pub(crate) struct PrecomputeBarrierHook {
    pub entered_tx: std::sync::mpsc::SyncSender<()>,
    pub release_rx: std::sync::mpsc::Receiver<()>,
}

type WriteTask = Box<dyn FnOnce(&mut Connection) + Send + 'static>;

#[derive(Debug, Clone)]
pub struct FeedRecord {
    pub item: FeedItem,
    pub canonical_feed_url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub etag_source_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewFeedRecord {
    pub id: Option<String>,
    pub url: String,
    pub canonical_feed_url: String,
    pub site_url: Option<String>,
    pub title: String,
    pub description: String,
    pub folder: String,
    pub fetch_interval_min: i64,
    pub fetch_full_text: bool,
}

#[derive(Debug, Clone)]
pub struct RssIngestArticle {
    pub feed_id: String,
    pub guid: String,
    pub original_url: String,
    pub canonical_url: String,
    pub title: String,
    pub author: Option<String>,
    pub site_name: Option<String>,
    pub published_at: Option<String>,
    pub excerpt: String,
    pub content_markdown: String,
    pub content_html: String,
    pub clipped_at: i64,
    pub pending_image_urls: Vec<String>,
    pub referrer_url: Option<String>,
    pub initial_pending_retry_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RssUpsertOutcome {
    Inserted {
        article_id: String,
        content_revision: i64,
    },
    /// Existing article was newly linked to this feed (first association in `feed_entries`).
    LinkedExisting {
        article_id: String,
    },
    /// Article was already associated with this feed (pure duplicate).
    Duplicate {
        article_id: String,
    },
    SkippedConflict,
    SkippedTrashed,
    SkippedFeedDeleted,
}

#[derive(Debug, Clone)]
pub struct UpgradeFullTextOutcome {
    pub article: ArticleDetail,
    pub upgraded: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ArticleFullTextMeta {
    pub trash_generation: i64,
    pub frozen: bool,
    pub id: String,
    pub original_url: String,
    pub source_type: String,
    pub user_edited: bool,
    pub content_revision: i64,
    pub highlight_count: i64,
}

struct DatabaseInner {
    db_path: PathBuf,
    media_root: PathBuf,
    writer_tx: Option<tokio_mpsc::Sender<WriteTask>>,
    writer_thread: Option<std::thread::JoinHandle<()>>,
    read_pool: Mutex<Vec<Connection>>,
    read_sem: Arc<Semaphore>,
    /// Non-optional cross-process lock handle on `<data_dir>/.kuu.lock`: compile-time
    /// guarantee that no lockless `Database` instance can exist. Held until writer thread exits.
    _instance_lock: File,
}

impl Drop for DatabaseInner {
    fn drop(&mut self) {
        // Close writer channel first so the writer thread finishes any queued writes and exits
        // BEFORE `_instance_lock` is released.
        self.writer_tx.take();
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Fail-closed cross-process lock acquisition on `<data_dir>/.kuu.lock`:
/// - `try_lock()` -> `Ok((file, true))` (exclusive startup lock: caller runs GC then MUST downgrade to `lock_shared`)
/// - `try_lock()` -> `Err(WouldBlock)` -> acquires `lock_shared()` -> `Ok((file, false))` (skip GC, hold shared lock)
/// - Any open or lock I/O error -> `Err(...)` (refuse lockless startup / writes!)
fn acquire_process_lock(data_dir: &Path) -> Result<(File, bool), String> {
    let lock_path = data_dir.join(".kuu.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("Failed opening process lock {}: {e}", lock_path.display()))?;

    match file.try_lock() {
        Ok(()) => Ok((file, true)),
        Err(std::fs::TryLockError::WouldBlock) => {
            file.lock_shared().map_err(|e| {
                format!(
                    "Failed acquiring shared runtime lock {}: {e}",
                    lock_path.display()
                )
            })?;
            Ok((file, false))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(format!(
            "Failed acquiring exclusive startup lock {}: {e}",
            lock_path.display()
        )),
    }
}

#[derive(Clone)]
pub struct Database {
    inner: Arc<DatabaseInner>,
}

/// Chosen by the trusted entry point, never deserialized from a clip payload.
#[derive(Clone, Copy)]
pub enum ClipOrigin {
    Browser,
    Manual,
}

#[derive(Clone, Copy)]
enum ArticleScope {
    Visible = 0,
    #[cfg(any(test, debug_assertions))]
    Stress = 1,
}

impl Database {
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir).map_err(|e| format!("mkdir data_dir failed: {e}"))?;
        let media_root = data_dir.join("media");
        std::fs::create_dir_all(&media_root).map_err(|e| format!("mkdir media failed: {e}"))?;

        // P1-1: Fail-closed cross-process lock acquisition BEFORE opening/migrating SQLite.
        let (lock_file, has_exclusive_startup) = acquire_process_lock(data_dir)?;

        let db_path = data_dir.join("kuu.sqlite");
        let mut writer_conn = Connection::open(&db_path)
            .map_err(|e| format!("Failed opening SQLite database: {e}"))?;
        let version: i64 = writer_conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(format!("Unsupported future database version {version}"));
        }
        if version != CURRENT_SCHEMA_VERSION && !has_exclusive_startup {
            return Err("升级前请退出其他 Kuu 实例".into());
        }
        configure_writer_connection(&writer_conn)?;
        run_migrations(&mut writer_conn)?;
        if has_exclusive_startup {
            // Plan v2.2 iron rule: unified startup-only disk GC runs strictly BEFORE any media
            // workers start and ONLY while exclusively holding LOCK_EX on `.kuu.lock`.
            run_startup_media_gc(&mut writer_conn, &media_root);
            // Atomically downgrade LOCK_EX -> LOCK_SH; fail-closed if downgrade fails!
            lock_file.lock_shared().map_err(|e| {
                format!("Failed downgrading process lock to shared runtime mode: {e}")
            })?;
        }

        let (writer_tx, mut writer_rx) = tokio_mpsc::channel::<WriteTask>(WRITER_QUEUE_CAPACITY);
        let writer_thread = std::thread::Builder::new()
            .name("kuu-sqlite-writer".to_string())
            .spawn(move || {
                while let Some(task) = writer_rx.blocking_recv() {
                    task(&mut writer_conn);
                }
            })
            .map_err(|e| format!("Failed spawning writer thread: {e}"))?;

        Ok(Self {
            inner: Arc::new(DatabaseInner {
                db_path,
                media_root,
                writer_tx: Some(writer_tx),
                writer_thread: Some(writer_thread),
                read_pool: Mutex::new(Vec::new()),
                read_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_READERS)),
                _instance_lock: lock_file,
            }),
        })
    }

    pub fn media_root(&self) -> &Path {
        &self.inner.media_root
    }

    async fn run_write<T, F>(&self, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, String> + Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        let task: WriteTask = Box::new(move |conn| {
            let res = f(conn);
            let _ = reply_tx.send(res);
        });
        let tx = self
            .inner
            .writer_tx
            .as_ref()
            .ok_or_else(|| "Database writer thread is unavailable".to_string())?;
        tx.send(task)
            .await
            .map_err(|_| "Database writer thread is unavailable".to_string())?;
        reply_rx
            .await
            .map_err(|_| "Database writer dropped reply channel".to_string())?
    }

    async fn run_read<T, F>(&self, f: F) -> Result<T, String>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, String> + Send + 'static,
    {
        let _permit = self
            .inner
            .read_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "Read semaphore closed".to_string())?;
        let inner = self.inner.clone();

        tokio::task::spawn_blocking(move || {
            let conn = {
                let mut guard = inner
                    .read_pool
                    .lock()
                    .map_err(|_| "Read pool lock poisoned".to_string())?;
                guard.pop()
            };

            let conn = match conn {
                Some(c) => c,
                None => open_readonly_connection(&inner.db_path)?,
            };

            let res = f(&conn);

            if let Ok(mut guard) = inner.read_pool.lock() {
                if guard.len() < MAX_CONCURRENT_READERS {
                    guard.push(conn);
                }
            }
            res
        })
        .await
        .map_err(|e| format!("Read task join error: {e}"))?
    }

    pub async fn check_url_exists(
        &self,
        raw_url: &str,
    ) -> Result<Option<(String, String, String)>, String> {
        let canonical = canonicalize_url(raw_url)?;
        self.run_read(move |conn| {
            conn.query_row("SELECT id, title, status FROM articles WHERE canonical_url = ?1 AND is_stress=0 AND trashed_at IS NULL", params![canonical], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()
            .map_err(|e| format!("check_url_exists query failed: {e}"))
        })
        .await
    }

    pub async fn upsert_clip(
        &self,
        origin: ClipOrigin,
        payload: ClipPayload,
    ) -> Result<ClipResponse, String> {
        let source_type = match origin {
            ClipOrigin::Browser => "clip",
            ClipOrigin::Manual => "manual",
        };
        if payload
            .source_type
            .as_deref()
            .is_some_and(|s| s != source_type)
        {
            return Err("此入口不支持指定的剪存来源".into());
        }
        if payload.force_overwrite.unwrap_or(false) {
            return Err("已保存的原文不能覆盖".into());
        }
        let canonical_url = if matches!(origin, ClipOrigin::Manual) && payload.url.trim().is_empty()
        {
            format!("kuu-local:manual/{}", Uuid::new_v4())
        } else {
            let trimmed = payload.url.trim();
            if matches!(origin, ClipOrigin::Manual) {
                let u = url::Url::parse(trimmed).map_err(|_| "来源网址格式有误")?;
                if !(trimmed.to_ascii_lowercase().starts_with("https://")
                    || trimmed.to_ascii_lowercase().starts_with("http://"))
                    || !u.username().is_empty()
                    || u.password().is_some()
                    || u.host().is_none()
                {
                    return Err("请填写有效的 HTTP 或 HTTPS 网址，或留空".into());
                }
            }
            canonicalize_url(trimmed)?
        };
        let title = payload.title.trim().to_string();
        if title.is_empty() {
            return Err("Article title must not be empty".to_string());
        }
        if payload.content_markdown.trim().is_empty() {
            return Err("Article content must not be empty".to_string());
        }
        if payload.content_markdown.len() > 8 * 1024 * 1024 {
            return Err("Article content exceeds 8 MiB limit".to_string());
        }

        let status =
            validate_article_status(payload.status.as_deref().unwrap_or("inbox"))?.to_string();
        let provided = payload.excerpt;

        let incoming_tags: Option<Vec<String>> = payload.tags.map(|list| {
            list.into_iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .take(32)
                .collect()
        });

        let now = Utc::now().timestamp_millis();
        let content_html = payload.content_html.unwrap_or_default();
        let author = payload.author.and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        });
        let site_name = payload.site_name.and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        });
        let published_at = payload.published_at.and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        });
        let original_url = payload.url.trim().to_string();
        let content_md = payload.content_markdown;
        let clip_pending_urls: Vec<String> = payload
            .images
            .as_ref()
            .map(|imgs| {
                let raw: Vec<String> = imgs.iter().map(|c| c.original_url.clone()).collect();
                sanitize_image_candidate_urls(&raw, MAX_CLIP_IMAGES_PER_ARTICLE)
            })
            .unwrap_or_default();

        // Pre-tokenize incoming large body on blocking thread pool (keeps Tokio reactor responsive)
        let md_for_tok = content_md.clone();
        let (pre_content_tokens, excerpt, (word_count, reading_time_min)) =
            tokio::task::spawn_blocking(move || {
                (
                    tokenize_to_index_string(&md_for_tok),
                    build_excerpt(&md_for_tok, provided.as_deref()),
                    estimate_reading_stats(&md_for_tok),
                )
            })
            .await
            .map_err(|e| format!("Tokenize join error: {e}"))?;

        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin clip transaction failed: {e}"))?;

            let existing = tx.query_row(
                "SELECT id, NULLIF(TRIM(author),''), tags_json, is_stress, rowid FROM articles WHERE canonical_url = ?1 AND trashed_at IS NULL",
                [&canonical_url], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?, r.get::<_, bool>(3)?, r.get::<_, i64>(4)?)),
            ).optional().map_err(|e| e.to_string())?;

            let (article_id, deduplicated) =
                if let Some((id, old_author, old_tags_json, hidden, rowid)) = existing {
                    if hidden {
                        return Err("这个网址暂时无法保存，请换一个网址".into());
                    }
                    // Merge tags safely: omit or empty incoming tags preserves existing user tags
                    let old_tags: Vec<String> = serde_json::from_str(&old_tags_json).map_err(|_| "原有标签无法读取，已保留原文".to_string())?;
                    let merged_tags = match incoming_tags {
                        Some(ref inc) if !inc.is_empty() => {
                            let mut seen = HashSet::new();
                            let mut merged = Vec::new();
                            for t in old_tags.into_iter().chain(inc.iter().cloned()) {
                                if seen.insert(t.clone()) {
                                    merged.push(t);
                                }
                            }
                            merged
                        }
                        _ => old_tags,
                    };
                    let merged_tags_json = serde_json::to_string(&merged_tags)
                        .map_err(|e| format!("Serialize merged tags failed: {e}"))?;
                    // A duplicate can fill missing metadata, never replace the original or its media.
                    tx.execute(
                        "UPDATE articles SET author=CASE WHEN ?2 IS NOT NULL AND COALESCE(TRIM(author),'')='' THEN ?2 ELSE author END,
                         site_name=COALESCE(site_name,?3),
                         published_at=COALESCE(published_at,?4), tags_json=?5,media_pinned_at=coalesce(media_pinned_at,?6),clip_frozen_at=coalesce(clip_frozen_at,?6) WHERE id=?1",
                        params![id, author, site_name, published_at, merged_tags_json,now],
                    ).map_err(|e| e.to_string())?;
                    if let (None, Some(name)) = (old_author, author) {
                        tx.execute("UPDATE articles_fts SET author_tokens=?2 WHERE rowid=?1",
                            params![rowid, tokenize_to_index_string(&name)]).map_err(|e| e.to_string())?;
                    }
                    (id, true)
                } else {
                    let id = Uuid::new_v4().to_string();
                    let tags_json = serde_json::to_string(&incoming_tags.unwrap_or_default())
                        .map_err(|e| format!("Serialize tags failed: {e}"))?;
                    tx.execute(
                        "INSERT INTO articles (
                            id, canonical_url, original_url, title, author, site_name, published_at,
                            clipped_at, updated_at, status, source_type, excerpt, content_markdown,
                            content_html, word_count, reading_time_min, tags_json, is_starred,
                            scroll_progress, user_edited, is_stress, content_revision,media_pinned_at,clip_frozen_at
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 0, 0.0, 0, 0, 1,?8,?8)",
                        params![
                            id,
                            canonical_url,
                            original_url,
                            title,
                            author,
                            site_name,
                            published_at,
                            now,
                            status,
                            source_type,
                            excerpt,
                            content_md,
                            content_html,
                            word_count,
                            reading_time_min,
                            tags_json,
                        ],
                    )
                    .map_err(|e| format!("Insert article failed: {e}"))?;
                    let rowid = tx.last_insert_rowid();
                    insert_pending_media_rows_tx(
                        &tx,
                        &id,
                        1,
                        &clip_pending_urls,
                        (!original_url.is_empty()).then_some(canonical_url.as_str()),
                        0,
                        now,
                    )?;
                    rebuild_article_fts_conn(&tx, rowid, &id, &title, &excerpt,
                        &pre_content_tokens, author.as_deref().unwrap_or(""))?;
                    (id, false)
                };

            let detail = load_article_detail_conn(&tx, &article_id)?
                .ok_or_else(|| "Article disappeared after write".to_string())?;
            let queue_urls = if deduplicated {
                let mut stmt = tx.prepare(
                    "SELECT p.original_url FROM article_pending_media p
                     WHERE p.article_id=?1 AND p.content_revision=?2
                     AND p.attempt_count<?3 AND p.next_retry_at<=?4
                     AND NOT EXISTS (SELECT 1 FROM article_media m WHERE m.article_id=p.article_id
                                     AND m.original_url=p.original_url)
                     ORDER BY p.rowid LIMIT ?5"
                ).map_err(|e| e.to_string())?;
                let rows = stmt.query_map(params![article_id, detail.summary.content_revision,
                    MAX_MEDIA_RETRY_ATTEMPTS, now, MAX_CLIP_IMAGES_PER_ARTICLE], |r| r.get(0))
                    .map_err(|e| e.to_string())?;
                rows.collect::<Result<Vec<String>, _>>().map_err(|e| e.to_string())?
            } else { clip_pending_urls };
            tx.commit()
                .map_err(|e| format!("Commit clip transaction failed: {e}"))?;

            Ok(ClipResponse {
                article: detail,
                deduplicated,
                preserved_user_edits: deduplicated,
                queue_urls,
            })
        })
        .await
    }

    /// Strictly add-only RSS ingestion: NEVER overwrites existing articles (content, title,
    /// status, star, tags, or scroll progress). Supports multi-feed linking to the same URL and
    /// skips dual-key conflicts where `(feed_id, guid)` and `canonical_url` resolve to different articles.
    pub async fn upsert_rss_item(
        &self,
        item: RssIngestArticle,
        require_feed_enabled: bool,
    ) -> Result<RssUpsertOutcome, String> {
        let now = Utc::now().timestamp_millis();
        let md_for_tok = item.content_markdown.clone();
        let pre_content_tokens =
            tokio::task::spawn_blocking(move || tokenize_to_index_string(&md_for_tok))
                .await
                .map_err(|e| format!("RSS tokenize join error: {e}"))?;
        let (word_count, reading_time_min) = estimate_reading_stats(&item.content_markdown);

        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin RSS ingest tx failed: {e}"))?;

            let feed_enabled: Option<i64> = tx
                .query_row(
                    "SELECT enabled FROM feeds WHERE id = ?1",
                    params![item.feed_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| format!("Check feed existence failed: {e}"))?;

            match feed_enabled {
                None => return Ok(RssUpsertOutcome::SkippedFeedDeleted),
                Some(0) if require_feed_enabled => return Ok(RssUpsertOutcome::SkippedFeedDeleted),
                _ => {}
            }

            // A hidden GUID still owns its unique key, even if the feed
            // later points that GUID at an unrelated, previously unseen URL.
            let by_guid = tx.query_row(
                "SELECT fe.article_id, a.is_stress,a.trashed_at IS NOT NULL FROM feed_entries fe
                 JOIN articles a ON a.id=fe.article_id WHERE fe.feed_id=?1 AND fe.guid=?2",
                params![item.feed_id, item.guid],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?,r.get::<_,bool>(2)?)),
            ).optional().map_err(|e| format!("Lookup feed_entries by guid failed: {e}"))?;
            let trashed_guid=by_guid.as_ref().is_some_and(|v|v.2);let by_guid = match by_guid {
                Some((_, true,_)) => return Ok(RssUpsertOutcome::SkippedConflict),
                other => other.map(|(id, _,_)| id),
            };

            let by_url: Option<(String, i64)> = tx
                .query_row(
                    "SELECT id, is_stress FROM articles WHERE canonical_url = ?1 AND trashed_at IS NULL",
                    params![item.canonical_url],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| format!("Lookup article by canonical_url failed: {e}"))?;

            if let Some((_, is_stress)) = by_url {
                if is_stress != 0 {
                    return Ok(RssUpsertOutcome::SkippedConflict);
                }
            }
            let by_url_id = by_url.map(|(id, _)| id);

            if trashed_guid {return Ok(if by_url_id.is_some(){RssUpsertOutcome::SkippedConflict}else{RssUpsertOutcome::SkippedTrashed})}
            if by_url_id.is_none() && tx.query_row("SELECT EXISTS(SELECT 1 FROM articles WHERE canonical_url=?1 AND trashed_at IS NOT NULL)",[&item.canonical_url],|r|r.get::<_,bool>(0)).map_err(|e|e.to_string())? {return Ok(RssUpsertOutcome::SkippedTrashed)}
            match (by_guid, by_url_id) {
                (Some(guid_article_id), Some(url_article_id)) if guid_article_id != url_article_id => {
                    eprintln!(
                        "[kuu] RSS dedup conflict in feed {}: guid mapped to {} while canonical_url mapped to {}; skipping",
                        item.feed_id, guid_article_id, url_article_id
                    );
                    Ok(RssUpsertOutcome::SkippedConflict)
                }
                (Some(existing_id), _) | (None, Some(existing_id)) => {
                    let already_in_feed: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM feed_entries WHERE feed_id = ?1 AND article_id = ?2",
                            params![item.feed_id, existing_id],
                            |r| r.get(0),
                        )
                        .map_err(|e| format!("Check existing feed_entries association failed: {e}"))?;
                    let inserted = tx
                        .execute(
                            "INSERT OR IGNORE INTO feed_entries (feed_id, guid, article_id, published_at, fetched_at)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![item.feed_id, item.guid, existing_id, item.published_at, now],
                        )
                        .map_err(|e| format!("Link existing article to feed_entries failed: {e}"))?;
                    tx.commit()
                        .map_err(|e| format!("Commit RSS link tx failed: {e}"))?;
                    if already_in_feed == 0 && inserted > 0 {
                        Ok(RssUpsertOutcome::LinkedExisting {
                            article_id: existing_id,
                        })
                    } else {
                        Ok(RssUpsertOutcome::Duplicate {
                            article_id: existing_id,
                        })
                    }
                }
                (None, None) => {
                    let article_id = Uuid::new_v4().to_string();
                    tx.execute(
                        "INSERT INTO articles (
                            id, canonical_url, original_url, title, author, site_name, published_at,
                            clipped_at, updated_at, status, source_type, excerpt, content_markdown,
                            content_html, word_count, reading_time_min, tags_json, is_starred,
                            scroll_progress, user_edited, is_stress, content_revision
                        ) VALUES (
                            ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                            ?8, ?9, 'inbox', 'rss', ?10, ?11,
                            ?12, ?13, ?14, '[]', 0,
                            0.0, 0, 0, 1
                        )",
                        params![
                            article_id,
                            item.canonical_url,
                            item.original_url,
                            item.title,
                            item.author,
                            item.site_name,
                            item.published_at,
                            item.clipped_at,
                            now,
                            item.excerpt,
                            item.content_markdown,
                            item.content_html,
                            word_count,
                            reading_time_min,
                        ],
                    )
                    .map_err(|e| format!("Insert RSS article failed: {e}"))?;
                    let rowid = tx.last_insert_rowid();

                    rebuild_article_fts_conn(
                        &tx,
                        rowid,
                        &article_id,
                        &item.title,
                        &item.excerpt,
                        &pre_content_tokens,
                        item.author.as_deref().unwrap_or(""),
                    )?;

                    tx.execute(
                        "INSERT INTO feed_entries (feed_id, guid, article_id, published_at, fetched_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![item.feed_id, item.guid, article_id, item.published_at, now],
                    )
                    .map_err(|e| format!("Insert feed_entries failed: {e}"))?;

                    // P1-1: Atomically persist revision-1 pending image candidates inside the SAME
                    // transaction as the new RSS article and `feed_entries` row (never swallowed!).
                    let valid_pending =
                        sanitize_image_candidate_urls(&item.pending_image_urls, MAX_IMAGES_PER_ARTICLE);
                    insert_pending_media_rows_tx(
                        &tx,
                        &article_id,
                        1,
                        &valid_pending,
                        item.referrer_url.as_deref(),
                        item.initial_pending_retry_at.max(0),
                        now,
                    )?;

                    tx.commit()
                        .map_err(|e| format!("Commit RSS insert tx failed: {e}"))?;
                    Ok(RssUpsertOutcome::Inserted {
                        article_id,
                        content_revision: 1,
                    })
                }
            }
        })
        .await
    }

    pub(crate) async fn require_active(&self, id: String, g: i64) -> Result<(), String> {
        self.run_read(move |conn| {
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            active(&tx, &id, g)
        })
        .await
    }
    pub async fn get_article_for_full_text_check(
        &self,
        id: String,
    ) -> Result<Option<ArticleFullTextMeta>, String> {
        self.run_read(move |conn| {
            conn.query_row(
                "SELECT a.id, a.original_url, a.source_type, a.user_edited, a.content_revision,
                        (SELECT COUNT(*) FROM highlights h WHERE h.article_id = a.id) AS hl_cnt,a.trash_generation,a.clip_frozen_at IS NOT NULL
                 FROM articles a WHERE a.id = ?1 AND a.is_stress=0 AND a.trashed_at IS NULL",
                params![id],
                |row| {
                    Ok(ArticleFullTextMeta {
                        id: row.get(0)?,
                        original_url: row.get(1)?,
                        source_type: row.get(2)?,
                        user_edited: row.get::<_, i64>(3)? != 0,
                        content_revision: row.get(4)?,
                        highlight_count: row.get(5)?,trash_generation:row.get(6)?,frozen:row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(|e| format!("Query article full-text meta failed: {e}"))
        })
        .await
    }

    /// Pre-network eligibility check for background automatic full-text fetch.
    pub async fn check_feed_auto_fulltext_eligible(
        &self,
        feed_id: String,
        article_id: String,
    ) -> Result<bool, String> {
        self.run_read(move |conn| {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*)
                     FROM feeds f
                     JOIN feed_entries fe ON fe.feed_id = f.id
                     JOIN articles a ON a.id=fe.article_id AND a.is_stress=0 AND a.trashed_at IS NULL AND a.clip_frozen_at IS NULL
                     WHERE f.id = ?1
                       AND f.enabled = 1
                       AND f.fetch_full_text = 1
                       AND fe.article_id = ?2",
                    params![feed_id, article_id],
                    |r| r.get(0),
                )
                .map_err(|e| format!("Check auto full-text feed eligibility failed: {e}"))?;
            Ok(count > 0)
        })
        .await
    }

    /// Finds an enabled, `fetch_full_text = 1` subscribed feed linked to `article_id`.
    /// Returns `None` if the article is unsubscribed, paused, or opted out of auto full-text.
    pub async fn find_eligible_auto_fulltext_feed_for_article(
        &self,
        article_id: String,
    ) -> Result<Option<String>, String> {
        self.run_read(move |conn| {
            conn.query_row(
                "SELECT f.id
                 FROM feeds f
                 JOIN feed_entries fe ON fe.feed_id = f.id
                 JOIN articles a ON a.id=fe.article_id AND a.is_stress=0 AND a.trashed_at IS NULL AND a.clip_frozen_at IS NULL
                 WHERE fe.article_id = ?1
                   AND f.enabled = 1
                   AND f.fetch_full_text = 1
                 ORDER BY f.updated_at DESC, f.id ASC
                 LIMIT 1",
                params![article_id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("Find eligible auto full-text feed failed: {e}"))
        })
        .await
    }

    /// Lists distinct rev-1 RSS articles in a feed that are eligible for automatic full-text backfill
    /// (unedited, zero highlights), ordered newest-first with keyset cursor pagination so older
    /// articles are never starved behind previously attempted rev-1 items.
    pub async fn list_feed_articles_needing_fulltext(
        &self,
        feed_id: String,
        after: Option<(i64, String)>,
        limit: usize,
    ) -> Result<Vec<(String, i64, i64, i64)>, String> {
        let cap = limit.clamp(1, 200) as i64;
        self.run_read(move |conn| {
            let mut out = Vec::new();
            if let Some((after_clipped_at, after_id)) = after {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT a.id, a.content_revision, a.clipped_at,a.trash_generation
                         FROM feed_entries fe
                         JOIN articles a ON a.id = fe.article_id
                         WHERE fe.feed_id = ?1
                           AND a.source_type = 'rss' AND a.is_stress=0 AND a.trashed_at IS NULL AND a.clip_frozen_at IS NULL
                           AND a.user_edited = 0
                           AND a.content_revision = 1
                           AND NOT EXISTS (SELECT 1 FROM highlights h WHERE h.article_id = a.id)
                           AND (a.clipped_at < ?2 OR (a.clipped_at = ?2 AND a.id < ?3))
                         ORDER BY a.clipped_at DESC, a.id DESC
                         LIMIT ?4",
                    )
                    .map_err(|e| {
                        format!("Prepare paged list_feed_articles_needing_fulltext failed: {e}")
                    })?;
                let rows = stmt
                    .query_map(params![feed_id, after_clipped_at, after_id, cap], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,r.get(3)?,
                        ))
                    })
                    .map_err(|e| {
                        format!("Query paged list_feed_articles_needing_fulltext failed: {e}")
                    })?;
                for row in rows {
                    out.push(row.map_err(|e| format!("Read fulltext candidate row failed: {e}"))?);
                }
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT a.id, a.content_revision, a.clipped_at,a.trash_generation
                         FROM feed_entries fe
                         JOIN articles a ON a.id = fe.article_id
                         WHERE fe.feed_id = ?1
                           AND a.source_type = 'rss' AND a.is_stress=0 AND a.trashed_at IS NULL AND a.clip_frozen_at IS NULL
                           AND a.user_edited = 0
                           AND a.content_revision = 1
                           AND NOT EXISTS (SELECT 1 FROM highlights h WHERE h.article_id = a.id)
                         ORDER BY a.clipped_at DESC, a.id DESC
                         LIMIT ?2",
                    )
                    .map_err(|e| format!("Prepare list_feed_articles_needing_fulltext failed: {e}"))?;
                let rows = stmt
                    .query_map(params![feed_id, cap], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,r.get(3)?,
                        ))
                    })
                    .map_err(|e| format!("Query list_feed_articles_needing_fulltext failed: {e}"))?;
                for row in rows {
                    out.push(row.map_err(|e| format!("Read fulltext candidate row failed: {e}"))?);
                }
            }
            Ok(out)
        })
        .await
    }

    /// Manual full-text upgrade (allowed even on unsubscribed RSS articles).
    pub async fn upgrade_article_full_text(
        &self,
        generation: i64,
        article_id: String,
        expected_content_revision: i64,
        new_markdown: String,
        new_html: String,
        new_excerpt: Option<String>,
    ) -> Result<UpgradeFullTextOutcome, String> {
        self.upgrade_article_full_text_with_media(
            generation,
            article_id,
            expected_content_revision,
            new_markdown,
            new_html,
            new_excerpt,
            Vec::new(),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upgrade_article_full_text_with_media(
        &self,
        generation: i64,
        article_id: String,
        expected_content_revision: i64,
        new_markdown: String,
        new_html: String,
        new_excerpt: Option<String>,
        pending_image_urls: Vec<String>,
        referrer_url: Option<String>,
    ) -> Result<UpgradeFullTextOutcome, String> {
        self.upgrade_full_text_with_candidates(
            generation,
            None,
            article_id,
            expected_content_revision,
            new_markdown,
            new_html,
            new_excerpt,
            FullTextMedia {
                remote_urls: sanitize_image_candidate_urls(
                    &pending_image_urls,
                    MAX_IMAGES_PER_ARTICLE,
                ),
                ..Default::default()
            },
            referrer_url,
        )
        .await
    }

    /// Background automatic full-text upgrade: inside the SAME SQLite write transaction,
    /// re-verifies that `feeds` row still exists, `enabled = 1`, `fetch_full_text = 1`,
    /// AND `feed_entries` still links `(feed_id, article_id)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn upgrade_article_full_text_auto(
        &self,
        generation: i64,
        feed_id: String,
        article_id: String,
        expected_content_revision: i64,
        new_markdown: String,
        new_html: String,
        new_excerpt: Option<String>,
    ) -> Result<UpgradeFullTextOutcome, String> {
        self.upgrade_article_full_text_auto_with_media(
            generation,
            feed_id,
            article_id,
            expected_content_revision,
            new_markdown,
            new_html,
            new_excerpt,
            Vec::new(),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upgrade_article_full_text_auto_with_media(
        &self,
        generation: i64,
        feed_id: String,
        article_id: String,
        expected_content_revision: i64,
        new_markdown: String,
        new_html: String,
        new_excerpt: Option<String>,
        pending_image_urls: Vec<String>,
        referrer_url: Option<String>,
    ) -> Result<UpgradeFullTextOutcome, String> {
        self.upgrade_full_text_with_candidates(
            generation,
            Some(feed_id),
            article_id,
            expected_content_revision,
            new_markdown,
            new_html,
            new_excerpt,
            FullTextMedia {
                remote_urls: sanitize_image_candidate_urls(
                    &pending_image_urls,
                    MAX_IMAGES_PER_ARTICLE,
                ),
                ..Default::default()
            },
            referrer_url,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn upgrade_full_text_with_candidates(
        &self,
        generation: i64,
        auto_feed_id: Option<String>,
        article_id: String,
        expected_content_revision: i64,
        new_markdown: String,
        new_html: String,
        new_excerpt: Option<String>,
        candidates: FullTextMedia,
        referrer_url: Option<String>,
    ) -> Result<UpgradeFullTextOutcome, String> {
        self.upgrade_article_full_text_inner(
            generation,
            auto_feed_id,
            article_id,
            expected_content_revision,
            new_markdown,
            new_html,
            new_excerpt,
            candidates,
            referrer_url,
            #[cfg(test)]
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn upgrade_article_full_text_inner(
        &self,
        generation: i64,
        auto_feed_id: Option<String>,
        article_id: String,
        expected_content_revision: i64,
        new_markdown: String,
        new_html: String,
        new_excerpt: Option<String>,
        candidates: FullTextMedia,
        referrer_url: Option<String>,
        #[cfg(test)] precompute_hook: Option<PrecomputeBarrierHook>,
    ) -> Result<UpgradeFullTextOutcome, String> {
        // P1-5: Phase 1 — read snapshot from concurrent readonly pool (NEVER touches writer thread).
        let read_id = article_id.clone();
        let read_snapshot = self
            .run_read(move |conn| {
                let conn = conn.unchecked_transaction().map_err(|e| e.to_string())?;
                active(&conn,&read_id,generation)?;
                struct ReadSnapshot {
                    source_type: String,
                    user_edited: i64,
                    current_revision: i64,
                    old_markdown: String,
                    title: String,
                    author: Option<String>,
                    highlight_count: i64,
                }
                let snap_opt: Option<ReadSnapshot> = conn
                    .query_row(
                        "SELECT source_type, user_edited, content_revision, content_markdown,
                                title, author,
                                (SELECT COUNT(*) FROM highlights h WHERE h.article_id = articles.id) AS hl_cnt
                         FROM articles WHERE id = ?1 AND is_stress=0 AND trashed_at IS NULL",
                        params![read_id],
                        |row| {
                            Ok(ReadSnapshot {
                                source_type: row.get(0)?,
                                user_edited: row.get(1)?,
                                current_revision: row.get(2)?,
                                old_markdown: row.get(3)?,
                                title: row.get(4)?,
                                author: row.get(5)?,
                                highlight_count: row.get(6)?,
                            })
                        },
                    )
                    .optional()
                    .map_err(|e| format!("Read snapshot for full-text upgrade failed: {e}"))?;
                let Some(snap) = snap_opt else {
                    return Ok(None);
                };
                let detail = load_article_detail_conn(&conn, &read_id)?
                    .ok_or_else(|| "Article disappeared during snapshot read".to_string())?;
                Ok(Some((
                    snap.source_type,
                    snap.user_edited,
                    snap.current_revision,
                    snap.old_markdown,
                    snap.title,
                    snap.author,
                    snap.highlight_count,
                    detail,
                )))
            })
            .await?;

        let Some((
            snap_source_type,
            snap_user_edited,
            snap_revision,
            snap_old_markdown,
            snap_title,
            snap_author,
            snap_highlight_count,
            snap_detail,
        )) = read_snapshot
        else {
            return Err(format!("Article not found: {article_id}"));
        };

        if snap_detail.summary.trash_generation != generation {
            return Err("StaleGeneration".into());
        }
        let quick_reject = if snap_detail.summary.clip_frozen_at.is_some() {
            Some("ArticleFrozen")
        } else if snap_source_type != "rss" {
            Some("仅支持对 RSS 来源文章抓取全文")
        } else if snap_user_edited != 0 {
            Some("文章已包含用户编辑，已保留现有正文")
        } else if snap_highlight_count > 0 {
            Some("已有高亮，已保留原文")
        } else if snap_revision != expected_content_revision {
            Some("文章正文版本已变化，请刷新后重试")
        } else {
            None
        };
        if let Some(reason) = quick_reject {
            return Ok(UpgradeFullTextOutcome {
                article: snap_detail,
                upgraded: false,
                reason: Some(reason.to_string()),
            });
        }

        // P1-5: Phase 2 — run ALL heavy CPU work (O(n) visible-text anti-downgrade check,
        // reading stats, excerpt build, and full jieba FTS tokenization) off the SQLite writer thread!
        let old_md_for_cpu = snap_old_markdown;
        let new_md_for_cpu = new_markdown.clone();
        let new_excerpt_for_cpu = new_excerpt.clone();
        let title_for_cpu = snap_title;
        let author_for_cpu = snap_author.clone().unwrap_or_default();

        struct PrecomputedUpgrade {
            is_richer: bool,
            word_count: i64,
            reading_time_min: i64,
            final_excerpt: String,
            title_tokens: String,
            excerpt_tokens: String,
            content_tokens: String,
            author_tokens: String,
        }

        let precomputed = tokio::task::spawn_blocking(move || {
            let is_richer = is_significantly_richer_content(&old_md_for_cpu, &new_md_for_cpu);
            #[cfg(test)]
            if let Some(hook) = precompute_hook {
                let _ = hook.entered_tx.send(());
                let _ = hook.release_rx.recv();
            }
            if !is_richer {
                return PrecomputedUpgrade {
                    is_richer: false,
                    word_count: 0,
                    reading_time_min: 1,
                    final_excerpt: String::new(),
                    title_tokens: String::new(),
                    excerpt_tokens: String::new(),
                    content_tokens: String::new(),
                    author_tokens: String::new(),
                };
            }
            let (word_count, reading_time_min) = estimate_reading_stats(&new_md_for_cpu);
            let final_excerpt = build_excerpt(&new_md_for_cpu, new_excerpt_for_cpu.as_deref());
            let title_tokens = tokenize_to_index_string(&title_for_cpu);
            let excerpt_tokens = tokenize_to_index_string(&final_excerpt);
            let content_tokens = tokenize_to_index_string(&new_md_for_cpu);
            let author_tokens = tokenize_to_index_string(&author_for_cpu);
            PrecomputedUpgrade {
                is_richer: true,
                word_count,
                reading_time_min,
                final_excerpt,
                title_tokens,
                excerpt_tokens,
                content_tokens,
                author_tokens,
            }
        })
        .await
        .map_err(|e| format!("Full-text precompute join error: {e}"))?;

        if !precomputed.is_richer {
            return Ok(UpgradeFullTextOutcome {
                article: snap_detail,
                upgraded: false,
                reason: Some("抓取结果未比现有正文更完整，已保留原文".to_string()),
            });
        }

        // Only stage after the visible-text check. Dropping the future or a
        // queued write drops the temporary files, including on a stale revision.
        let FullTextMedia {
            remote_urls,
            inline,
            ordered_urls,
        } = candidates;
        let root = self.media_root().to_owned();
        let (staged, images) = if inline.is_empty() {
            (None, Vec::new())
        } else {
            tokio::task::spawn_blocking(move || {
                let mut staged = StagedMedia::new(&root);
                let images = inline
                    .into_iter()
                    .map(|p| staged.stage(p))
                    .collect::<Result<Vec<_>, String>>()?;
                Ok::<_, String>((Some(staged), images))
            })
            .await
            .map_err(|e| format!("Media staging join failed: {e}"))??
        };
        let (cancelled, _keep_alive) = oneshot::channel::<()>();

        // P1-5: Phase 3 — fast millisecond-level SQLite write transaction: re-verify invariants
        // (`content_revision == expected`, `user_edited == 0`, zero highlights, and auto feed flags)
        // and apply pre-tokenized UPDATE + FTS INSERT with ZERO heavy CPU work on the writer thread.
        let now = Utc::now().timestamp_millis();
        self.run_write(move |conn| {
            // Never acquire publication locks from a live SQLite transaction.
            // Locals drop in reverse order: rollback SQLite, undo new SHA links,
            // then release the file lock and the in-process mutex.
            let published = staged.as_ref().map(StagedMedia::publish).transpose()?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin upgrade_article_full_text tx failed: {e}"))?;

            active(&tx,&article_id,generation)?;let meta_opt: Option<(i64, String, i64, i64, i64)> = tx
                .query_row(
                    "SELECT rowid, source_type, user_edited, content_revision,
                            (SELECT COUNT(*) FROM highlights h WHERE h.article_id = articles.id) AS hl_cnt
                     FROM articles WHERE id = ?1 AND is_stress=0 AND trashed_at IS NULL",
                    params![article_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| format!("Lookup article for full-text upgrade failed: {e}"))?;

            let Some((rowid, source_type, user_edited, current_revision, highlight_count)) =
                meta_opt
            else {
                return Err(format!("Article not found: {article_id}"));
            };

            let reject = |tx: &Connection, reason: &str| -> Result<UpgradeFullTextOutcome, String> {
                let current = load_article_detail_conn(tx, &article_id)?
                    .ok_or_else(|| "Article disappeared during check".to_string())?;
                Ok(UpgradeFullTextOutcome {
                    article: current,
                    upgraded: false,
                    reason: Some(reason.to_string()),
                })
            };

            if let Some(ref fid) = auto_feed_id {
                let feed_flags: Option<(i64, i64)> = tx
                    .query_row(
                        "SELECT enabled, fetch_full_text FROM feeds WHERE id = ?1",
                        params![fid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| format!("Re-verify feed flags in auto full-text tx failed: {e}"))?;
                match feed_flags {
                    None => return reject(&tx, "订阅源已退订，取消自动抓取全文"),
                    Some((0, _)) => return reject(&tx, "订阅源已停用自动刷新，取消自动抓取全文"),
                    Some((_, 0)) => return reject(&tx, "订阅源已关闭自动抓取全文"),
                    Some(_) => {}
                }

                let linked: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM feed_entries WHERE feed_id = ?1 AND article_id = ?2",
                        params![fid, article_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| format!("Re-verify feed_entries link failed: {e}"))?;
                if linked == 0 {
                    return reject(&tx, "文章已与该订阅源解除关联，取消自动抓取全文");
                }
            }

            if source_type != "rss" {
                return reject(&tx, "仅支持对 RSS 来源文章抓取全文");
            }
            if user_edited != 0 {
                return reject(&tx, "文章已包含用户编辑，已保留现有正文");
            }
            if highlight_count > 0 {
                return reject(&tx, "已有高亮，已保留原文");
            }
            if current_revision != expected_content_revision {
                return reject(&tx, "文章正文版本已变化，请刷新后重试");
            }

            let (pinned,frozen):(bool,bool)=tx.query_row("SELECT media_pinned_at IS NOT NULL, clip_frozen_at IS NOT NULL FROM articles WHERE id=?1",[&article_id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(|e|e.to_string())?;
            if frozen {return reject(&tx,"ArticleFrozen")}
            media_refs::hold_replaced(&tx,&article_id,current_revision,pinned,&images)?;
            let affected=tx.execute(
                "UPDATE articles SET
                    content_markdown = ?2,
                    content_html = ?3,
                    excerpt = ?4,
                    word_count = ?5,
                    reading_time_min = ?6,
                    content_revision = content_revision + 1,
                    lead_image_hash = NULL,
                    updated_at = ?7
                 WHERE id = ?1 AND is_stress=0 AND trashed_at IS NULL AND source_type='rss' AND clip_frozen_at IS NULL AND user_edited=0 AND content_revision=?8 AND trash_generation=?9 AND NOT EXISTS(SELECT 1 FROM highlights WHERE article_id=?1)",
                params![
                    article_id,
                    new_markdown,
                    new_html,
                    precomputed.final_excerpt,
                    precomputed.word_count,
                    precomputed.reading_time_min,
                    now,expected_content_revision,generation,
                ],
            )
            .map_err(|e| format!("Update article full text failed: {e}"))?;if affected!=1{return Err("StaleGeneration".into())}

            tx.execute(
                "DELETE FROM article_media WHERE article_id = ?1",
                params![article_id],
            )
            .map_err(|e| format!("Clear stale article_media failed: {e}"))?;

            // Clear old-revision pending media rows and atomically seed new revision's parsed image candidates
            tx.execute(
                "DELETE FROM article_pending_media WHERE article_id = ?1",
                params![article_id],
            )
            .map_err(|e| format!("Clear stale article_pending_media failed: {e}"))?;

            let new_revision = current_revision + 1;
            // Atomically attach any pre-cached local inline images (decoded from HTML `data:image/...`)
            // inside the SAME transaction so the reader sees them immediately with zero broken-image flash.
            for media in &images {
                link_article_media_tx(&tx, &article_id, media, now)?;
            }
            tx.execute("DELETE FROM article_media_order WHERE article_id = ?1", [&article_id])
                .map_err(|e| format!("Clear stale cover order: {e}"))?;
            for (position, url) in ordered_urls.iter().enumerate() {
                tx.execute(
                    "INSERT INTO article_media_order(article_id, content_revision, position, original_url)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![article_id, new_revision, position as i64, url],
                ).map_err(|e| format!("Persist media order: {e}"))?;
            }

            insert_pending_media_rows_tx(
                &tx,
                &article_id,
                new_revision,
                &remote_urls,
                referrer_url.as_deref(),
                0,
                now,
            )?;

            refresh_ordered_cover(&tx, &article_id, new_revision)?;
            // Runtime GC only prunes DB rows; shared SHA-256 disk files are reclaimed exclusively at startup.
        let _ = prune_orphan_media_rows(&tx)?;

            // Duplicate clips may have filled a missing author without changing revision.
            let current_author: Option<String> = tx.query_row(
                "SELECT author FROM articles WHERE rowid=?1", [rowid], |r| r.get(0)
            ).map_err(|e| e.to_string())?;
            let author_tokens = if current_author == snap_author {
                precomputed.author_tokens
            } else {
                tokenize_to_index_string(current_author.as_deref().unwrap_or_default())
            };
            rebuild_article_fts_pretokenized_conn(
                &tx,
                rowid,
                &article_id,
                &precomputed.title_tokens,
                &precomputed.excerpt_tokens,
                &precomputed.content_tokens,
                &author_tokens,
            )?;

            let updated = load_article_detail_conn(&tx, &article_id)?
                .ok_or_else(|| "Article missing after full-text upgrade".to_string())?;
            for media in &images {
                if updated.media_map.get(&media.original_url)
                    .is_none_or(|asset| asset.sha256 != media.sha256)
                {
                    return Err("Incomplete inline media map".into());
                }
            }
            if cancelled.is_closed() {
                return Err("Full-text upgrade cancelled".into());
            }
            tx.commit()
                .map_err(|e| format!("Commit full-text upgrade failed: {e}"))?;
            if let Some(guard) = published {
                guard.commit();
            }

            Ok(UpgradeFullTextOutcome {
                article: updated,
                upgraded: true,
                reason: None,
            })
        })
        .await
    }

    /// Persists HTML-parsed image candidates into `article_pending_media` for the article's
    /// exact `content_revision`. Skips any URLs already cached in `article_media`.
    pub async fn enqueue_pending_media_rows(
        &self,
        generation: i64,
        article_id: String,
        content_revision: i64,
        urls: Vec<String>,
        referrer_url: Option<String>,
        replace_older_revisions: bool,
    ) -> Result<usize, String> {
        if urls.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().timestamp_millis();
        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin enqueue_pending_media_rows tx failed: {e}"))?;
            lifecycle::check_generation(&tx, &article_id, generation)?;

            let current_rev: Option<i64> = tx
                .query_row("SELECT content_revision FROM articles WHERE id = ?1 AND is_stress=0 AND trashed_at IS NULL", params![article_id], |r| r.get(0))
                .optional()
                .map_err(|e| format!("Check article content_revision for pending media failed: {e}"))?;

            if current_rev != Some(content_revision) {
                return Ok(0);
            }

            if replace_older_revisions {
                tx.execute(
                    "DELETE FROM article_pending_media WHERE article_id = ?1 AND content_revision != ?2",
                    params![article_id, content_revision],
                )
                .map_err(|e| format!("Prune older pending media failed: {e}"))?;
            }

            let mut inserted = 0usize;
            let mut seen = HashSet::new();
            for url in urls {
                if !seen.insert(url.clone()) {
                    continue;
                }
                let already_cached: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM article_media WHERE article_id = ?1 AND original_url = ?2",
                        params![article_id, url],
                        |r| r.get(0),
                    )
                    .map_err(|e| format!("Check existing article_media failed: {e}"))?;
                if already_cached > 0 {
                    continue;
                }
                let n = tx
                    .execute(
                        "INSERT OR IGNORE INTO article_pending_media (
                            article_id, content_revision, original_url, referrer_url,
                            attempt_count, next_retry_at, created_at
                        ) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)",
                        params![article_id, content_revision, url, referrer_url, now],
                    )
                    .map_err(|e| format!("Insert article_pending_media failed: {e}"))?;
                inserted += n;
            }

            tx.commit()
                .map_err(|e| format!("Commit enqueue_pending_media_rows tx failed: {e}"))?;
            Ok(inserted)
        })
        .await
    }

    /// Releases the initial auto-fulltext holdback (`next_retry_at > 0` while `attempt_count == 0`)
    /// so revision-1 summary images become immediately eligible when auto full-text falls back.
    // Keep feed eligibility and summary release in a single writer reservation.
    pub async fn check_feed_article_active(
        &self,
        feed_id: String,
        article_id: String,
        require_enabled: bool,
        generation: i64,
        revision: i64,
        release_summary: bool,
    ) -> Result<Eligibility, String> {
        self.run_write(move|c|{
            let tx=c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e|e.to_string())?;
            let state=tx.query_row("SELECT f.enabled,a.trash_generation,a.trashed_at,a.content_revision FROM feeds f
                LEFT JOIN articles a ON a.id=?2 AND a.is_stress=0 AND EXISTS(SELECT 1 FROM feed_entries WHERE feed_id=f.id AND article_id=a.id)
                WHERE f.id=?1",params![feed_id,article_id],|r| Ok((r.get::<_,bool>(0)?,r.get::<_,Option<i64>>(1)?,r.get::<_,Option<i64>>(2)?,r.get::<_,Option<i64>>(3)?))).optional().map_err(|e|e.to_string())?;
            match state {
                None=>return Ok(Eligibility::FeedUnavailable),
                Some((false,..)) if require_enabled=>return Ok(Eligibility::FeedUnavailable),
                Some((_,Some(g),..)) if g!=generation=>return Ok(Eligibility::StaleGeneration),
                Some((_,Some(_),None,Some(rev))) if rev==revision=>(),
                _=>return Ok(Eligibility::ArticleUnavailable),
            }
            if release_summary {
                tx.execute("UPDATE article_pending_media SET next_retry_at=0 WHERE article_id=? AND content_revision=? AND attempt_count=0",params![article_id,revision]).map_err(|e|e.to_string())?;
            }
            tx.commit().map_err(|e|e.to_string())?;
            Ok(Eligibility::Eligible)
        }).await
    }

    /// P1-3 / P2-1: Pre-download DB eligibility verification invoked by the media worker right
    /// before starting each HTTP GET.
    pub async fn check_media_download_eligibility(
        &self,
        generation: i64,
        article_id: String,
        expected_content_revision: i64,
        original_url: String,
        kind: MediaJobKind,
        now_ms: i64,
    ) -> Result<MediaDownloadEligibility, String> {
        self.run_read(move |conn| {
            let conn = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            lifecycle::check_generation(&conn,&article_id,generation)?;let current_rev: Option<i64> = conn
                .query_row(
                    "SELECT content_revision FROM articles WHERE id = ?1 AND is_stress=0 AND trashed_at IS NULL",
                    params![article_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| format!("Check media revision failed: {e}"))?;

            if current_rev != Some(expected_content_revision) {
                return Ok(MediaDownloadEligibility::AbortStaleRevision);
            }

            let already_cached: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM article_media WHERE article_id = ?1 AND original_url = ?2 LIMIT 1",
                    params![article_id, original_url],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| format!("Check existing article_media failed: {e}"))?;
            if already_cached.is_some() {
                return Ok(MediaDownloadEligibility::Skip);
            }

            let check_pending_due = || -> Result<MediaDownloadEligibility, String> {
                let pending_state: Option<(i64, i64)> = conn
                    .query_row(
                        "SELECT attempt_count, next_retry_at
                         FROM article_pending_media
                         WHERE article_id = ?1 AND content_revision = ?2 AND original_url = ?3
                         AND EXISTS (SELECT 1 FROM articles WHERE id=?1 AND is_stress=0 AND trashed_at IS NULL AND content_revision=?2)",
                        params![article_id, expected_content_revision, original_url],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| format!("Check pending media backoff state failed: {e}"))?;

                match pending_state {
                    Some((attempts, next_retry_at))
                        if attempts < MAX_MEDIA_RETRY_ATTEMPTS && next_retry_at <= now_ms =>
                    {
                        Ok(MediaDownloadEligibility::Proceed)
                    }
                    _ => Ok(MediaDownloadEligibility::Skip),
                }
            };

            match kind {
                MediaJobKind::Manual => Ok(MediaDownloadEligibility::Proceed),
                MediaJobKind::ManualRetry => check_pending_due(),
                MediaJobKind::ManualFeed { feed_id } => {
                    // Manual single-feed refresh allows refreshing paused feeds (does NOT require
                    // `f.enabled = 1`), but still requires `feed_entries` link AND due backoff state.
                    let linked: Option<i64> = conn
                        .query_row(
                            "SELECT 1 FROM feed_entries WHERE feed_id = ?1 AND article_id = ?2 LIMIT 1",
                            params![feed_id, article_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| format!("Check ManualFeed link failed: {e}"))?;
                    if linked.is_none() {
                        return Ok(MediaDownloadEligibility::Skip);
                    }
                    check_pending_due()
                }
                MediaJobKind::AutoRss { feed_id } => {
                    let enabled_link: Option<i64> = match feed_id {
                        Some(fid) => conn
                            .query_row(
                                "SELECT 1
                                 FROM feed_entries fe
                                 JOIN feeds f ON f.id = fe.feed_id
                                 WHERE fe.feed_id = ?1 AND fe.article_id = ?2 AND f.enabled = 1
                                 LIMIT 1",
                                params![fid, article_id],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| format!("Check AutoRss feed link failed: {e}"))?,
                        None => conn
                            .query_row(
                                "SELECT 1
                                 FROM feed_entries fe
                                 JOIN feeds f ON f.id = fe.feed_id
                                 WHERE fe.article_id = ?1 AND f.enabled = 1
                                 LIMIT 1",
                                params![article_id],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| format!("Check global AutoRss feed link failed: {e}"))?,
                    };
                    if enabled_link.is_none() {
                        return Ok(MediaDownloadEligibility::Skip);
                    }
                    check_pending_due()
                }
            }
        })
        .await
    }

    /// Records a media download/validation failure in `article_pending_media`.
    /// Permanent failures immediately exhaust `attempt_count = MAX_MEDIA_RETRY_ATTEMPTS` so they
    /// are never retried; transient failures apply exponential backoff `60s * 2^min(attempt-1, 8)`
    /// capped at 24h.
    pub async fn record_pending_media_failure(
        &self,
        generation: i64,
        article_id: String,
        content_revision: i64,
        original_url: String,
        error_msg: String,
        permanent: bool,
    ) -> Result<bool, String> {
        let now_ms = Utc::now().timestamp_millis();
        let truncated_err: String = error_msg.trim().chars().take(400).collect();
        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin pending failure: {e}"))?;
            lifecycle::check_generation(&tx,&article_id,generation)?;
            let prev: Option<i64> = tx
                .query_row(
                    "SELECT attempt_count FROM article_pending_media
                 WHERE article_id = ?1 AND content_revision = ?2 AND original_url = ?3
                         AND EXISTS (SELECT 1 FROM articles WHERE id=?1 AND is_stress=0 AND trashed_at IS NULL AND content_revision=?2)",
                    params![article_id, content_revision, original_url],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| format!("Query pending attempts: {e}"))?;
            let Some(prev) = prev else { return Ok(false) };
            let attempts = if permanent {
                MAX_MEDIA_RETRY_ATTEMPTS
            } else {
                prev.saturating_add(1).min(MAX_MEDIA_RETRY_ATTEMPTS)
            };
            let shift = attempts.saturating_sub(1).clamp(0, 8) as u32;
            let delay_ms = 60_000_i64
                .saturating_mul(1_i64 << shift)
                .min(MAX_MEDIA_BACKOFF_MS);
            let retry = if permanent {
                i64::MAX / 2
            } else {
                now_ms.saturating_add(delay_ms)
            };
            tx.execute(
                "UPDATE article_pending_media
                 SET attempt_count = ?4, next_retry_at = ?5, last_error = ?6
                 WHERE article_id = ?1 AND content_revision = ?2 AND original_url = ?3
                         AND EXISTS (SELECT 1 FROM articles WHERE id=?1 AND is_stress=0 AND trashed_at IS NULL AND content_revision=?2)",
                params![
                    article_id,
                    content_revision,
                    original_url,
                    attempts,
                    retry,
                    truncated_err
                ],
            )
            .map_err(|e| format!("Record pending media failure: {e}"))?;
            let changed = attempts == MAX_MEDIA_RETRY_ATTEMPTS
                && refresh_ordered_cover(&tx, &article_id, content_revision)?;
            tx.commit()
                .map_err(|e| format!("Commit pending failure: {e}"))?;
            Ok(changed)
        })
        .await
    }

    /// Queries due, uncached pending media items directly from `article_pending_media`:
    /// - Enforces `f.enabled = 1` whenever `feed_id.is_none()` (global backfill) OR `require_enabled_feed == true`
    /// - Enforces `attempt_count < MAX_MEDIA_RETRY_ATTEMPTS` and `next_retry_at <= now_ms`
    /// - Orders by `next_retry_at ASC, created_at ASC` so cached items are gone and article #51+ never starves!
    pub async fn list_pending_media_for_backfill(
        &self,
        feed_id: Option<String>,
        require_enabled_feed: bool,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<PendingMediaRecord>, String> {
        let cap = limit.clamp(1, 500) as i64;
        self.run_read(move |conn| {
            let mut out = Vec::new();
            match (feed_id, require_enabled_feed) {
                (None, _) => {
                    let mut stmt = conn
                        .prepare(
                            "SELECT pm.article_id, pm.content_revision, pm.original_url, pm.referrer_url,a.trash_generation
                             FROM article_pending_media pm
                             JOIN articles a ON a.id = pm.article_id AND a.content_revision = pm.content_revision
                             WHERE a.is_stress = 0 AND a.trashed_at IS NULL
                               AND pm.attempt_count < ?1
                               AND pm.next_retry_at <= ?2
                               AND NOT EXISTS (
                                   SELECT 1 FROM article_media am
                                   WHERE am.article_id = pm.article_id AND am.original_url = pm.original_url
                               )
                               AND EXISTS (
                                   SELECT 1 FROM feed_entries fe
                                   JOIN feeds f ON f.id = fe.feed_id
                                   WHERE fe.article_id = pm.article_id AND f.enabled = 1
                               )
                             ORDER BY pm.next_retry_at ASC, pm.created_at ASC, pm.rowid ASC
                             LIMIT ?3",
                        )
                        .map_err(|e| format!("Prepare global pending media backfill failed: {e}"))?;
                    let rows = stmt
                        .query_map(params![MAX_MEDIA_RETRY_ATTEMPTS, now_ms, cap], |r| {
                            Ok(PendingMediaRecord {trash_generation:r.get(4)?,
                                article_id: r.get(0)?,
                                content_revision: r.get(1)?,
                                original_url: r.get(2)?,
                                referrer_url: r.get(3)?,
                            })
                        })
                        .map_err(|e| format!("Query global pending media backfill failed: {e}"))?;
                    for r in rows {
                        out.push(r.map_err(|e| format!("Map pending media row failed: {e}"))?);
                    }
                }
                (Some(fid), true) => {
                    let mut stmt = conn
                        .prepare(
                            "SELECT pm.article_id, pm.content_revision, pm.original_url, pm.referrer_url,a.trash_generation
                             FROM article_pending_media pm
                             JOIN articles a ON a.id = pm.article_id AND a.content_revision = pm.content_revision
                             WHERE a.is_stress = 0 AND a.trashed_at IS NULL
                               AND pm.attempt_count < ?1
                               AND pm.next_retry_at <= ?2
                               AND NOT EXISTS (
                                   SELECT 1 FROM article_media am
                                   WHERE am.article_id = pm.article_id AND am.original_url = pm.original_url
                               )
                               AND EXISTS (
                                   SELECT 1 FROM feed_entries fe
                                   JOIN feeds f ON f.id = fe.feed_id
                                   WHERE fe.article_id = pm.article_id AND fe.feed_id = ?3 AND f.enabled = 1
                               )
                             ORDER BY pm.next_retry_at ASC, pm.created_at ASC, pm.rowid ASC
                             LIMIT ?4",
                        )
                        .map_err(|e| format!("Prepare enabled feed pending media backfill failed: {e}"))?;
                    let rows = stmt
                        .query_map(params![MAX_MEDIA_RETRY_ATTEMPTS, now_ms, fid, cap], |r| {
                            Ok(PendingMediaRecord {trash_generation:r.get(4)?,
                                article_id: r.get(0)?,
                                content_revision: r.get(1)?,
                                original_url: r.get(2)?,
                                referrer_url: r.get(3)?,
                            })
                        })
                        .map_err(|e| format!("Query enabled feed pending media backfill failed: {e}"))?;
                    for r in rows {
                        out.push(r.map_err(|e| format!("Map pending media row failed: {e}"))?);
                    }
                }
                (Some(fid), false) => {
                    let mut stmt = conn
                        .prepare(
                            "SELECT pm.article_id, pm.content_revision, pm.original_url, pm.referrer_url,a.trash_generation
                             FROM article_pending_media pm
                             JOIN articles a ON a.id = pm.article_id AND a.content_revision = pm.content_revision
                             WHERE a.is_stress = 0 AND a.trashed_at IS NULL
                               AND pm.attempt_count < ?1
                               AND pm.next_retry_at <= ?2
                               AND NOT EXISTS (
                                   SELECT 1 FROM article_media am
                                   WHERE am.article_id = pm.article_id AND am.original_url = pm.original_url
                               )
                               AND EXISTS (
                                   SELECT 1 FROM feed_entries fe
                                   WHERE fe.article_id = pm.article_id AND fe.feed_id = ?3
                               )
                             ORDER BY pm.next_retry_at ASC, pm.created_at ASC, pm.rowid ASC
                             LIMIT ?4",
                        )
                        .map_err(|e| format!("Prepare manual feed pending media backfill failed: {e}"))?;
                    let rows = stmt
                        .query_map(params![MAX_MEDIA_RETRY_ATTEMPTS, now_ms, fid, cap], |r| {
                            Ok(PendingMediaRecord {trash_generation:r.get(4)?,
                                article_id: r.get(0)?,
                                content_revision: r.get(1)?,
                                original_url: r.get(2)?,
                                referrer_url: r.get(3)?,
                            })
                        })
                        .map_err(|e| format!("Query manual feed pending media backfill failed: {e}"))?;
                    for r in rows {
                        out.push(r.map_err(|e| format!("Map pending media row failed: {e}"))?);
                    }
                }
            }
            Ok(out)
        })
        .await
    }

    /// Attaches a cached image to an article ONLY if the article still exists and its
    /// `content_revision` matches `expected_content_revision`. Cleans completed/stale rows
    /// in `article_pending_media` atomically inside the same write transaction.
    #[cfg(test)]
    pub async fn attach_media_to_article(
        &self,
        article_id: String,
        expected_content_revision: i64,
        media: CachedMedia,
    ) -> Result<bool, String> {
        self.attach_downloaded_media(
            0,
            article_id,
            expected_content_revision,
            media,
            MediaJobKind::Manual,
        )
        .await
    }

    pub async fn attach_downloaded_media(
        &self,
        generation: i64,
        article_id: String,
        expected_content_revision: i64,
        media: CachedMedia,
        kind: MediaJobKind,
    ) -> Result<bool, String> {
        let now = Utc::now().timestamp_millis();
        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin attach media tx failed: {e}"))?;
            lifecycle::check_generation(&tx, &article_id, generation)?;

            let current_rev: Option<i64> = tx
                .query_row("SELECT content_revision FROM articles WHERE id = ?1 AND is_stress=0 AND trashed_at IS NULL", params![article_id], |r| r.get(0))
                .optional()
                .map_err(|e| format!("Check article content_revision failed: {e}"))?;

            if current_rev != Some(expected_content_revision) {
                return Ok(false);
            }

            // All download kinds compete for the same URL. The IMMEDIATE
            // transaction pins the revision and serializes check + insert.
            let cached: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM article_media WHERE article_id=?1 AND original_url=?2)",
                params![article_id, media.original_url], |r| r.get(0),
            ).map_err(|e| format!("Check committed media mapping: {e}"))?;
            if !cached && kind == MediaJobKind::ManualRetry {
                let eligible: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM article_pending_media
                     WHERE article_id=?1 AND content_revision=?2 AND original_url=?3
                       AND attempt_count<?4 AND next_retry_at<=?5)",
                    params![article_id, expected_content_revision, media.original_url,
                        MAX_MEDIA_RETRY_ATTEMPTS, Utc::now().timestamp_millis()],
                    |r| r.get(0),
                ).map_err(|e| format!("Check media retry commit: {e}"))?;
                if !eligible { return Ok(false); }
            }
            tx.execute(
                "DELETE FROM article_pending_media
                 WHERE article_id = ?1 AND content_revision = ?2 AND original_url = ?3",
                params![article_id, expected_content_revision, media.original_url],
            )
            .map_err(|e| format!("Delete completed article_pending_media failed: {e}"))?;

            if cached {
                tx.commit().map_err(|e| format!("Commit redundant pending cleanup: {e}"))?;
                return Ok(false);
            }
            link_article_media_tx(&tx, &article_id, &media, now)?;

            // Legacy clips and summaries have no ranked full-text candidates.
            tx.execute(
                "UPDATE articles SET lead_image_hash = COALESCE(lead_image_hash, ?2)
                 WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM article_media_order
                 WHERE article_id = ?1 AND content_revision = ?3)",
                params![article_id, media.sha256, expected_content_revision],
            ).map_err(|e| format!("Update lead_image_hash failed: {e}"))?;
            refresh_ordered_cover(&tx, &article_id, expected_content_revision)?;

            tx.commit()
                .map_err(|e| format!("Commit attach media tx failed: {e}"))?;
            Ok(true)
        })
        .await
    }

    pub async fn get_article_media(
        &self,
        id: String,
    ) -> Result<Option<ArticleMediaResponse>, String> {
        self.read_media_snapshot(id, || {}).await
    }

    async fn read_media_snapshot(
        &self,
        id: String,
        after_header: impl FnOnce() + Send + 'static,
    ) -> Result<Option<ArticleMediaResponse>, String> {
        self.run_read(move |conn| {
            let conn = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            let row_opt: Option<(String, i64, Option<String>, i64)> = conn
                .query_row("SELECT id, content_revision, lead_image_hash,trash_generation FROM articles WHERE id = ?1 AND is_stress=0 AND trashed_at IS NULL", params![id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .optional()
                .map_err(|e| format!("Query article media header failed: {e}"))?;

            let Some((article_id, content_revision, lead_image_hash, trash_generation)) = row_opt
            else {
                return Ok(None);
            };
            after_header();
            let media_map = load_article_media_map_conn(&conn, &article_id)?;
            Ok(Some(ArticleMediaResponse {
                trash_generation,
                article_id,
                content_revision,
                lead_image_hash,
                media_map,
            }))
        })
        .await
    }

    pub async fn list_feeds(&self) -> Result<Vec<FeedItem>, String> {
        let records = self.list_feed_records().await?;
        Ok(records.into_iter().map(|r| r.item).collect())
    }

    pub async fn get_rss_stats(&self) -> Result<RssStats, String> {
        self.run_read(|conn| {
            conn.query_row(
                "SELECT
                    (SELECT COUNT(DISTINCT fe.article_id)
                     FROM feed_entries fe
                     JOIN articles a ON a.id = fe.article_id
                     WHERE a.is_stress = 0 AND a.trashed_at IS NULL) AS total_subscribed_articles,
                    (SELECT COUNT(*)
                     FROM articles a
                     WHERE a.source_type = 'rss' AND a.is_stress = 0 AND a.trashed_at IS NULL) AS total_rss_articles",
                [],
                |row| {
                    Ok(RssStats {
                        total_subscribed_articles: row.get(0)?,
                        total_rss_articles: row.get(1)?,
                    })
                },
            )
            .map_err(|e| format!("Query RSS stats failed: {e}"))
        })
        .await
    }

    pub async fn list_feed_records(&self) -> Result<Vec<FeedRecord>, String> {
        self.run_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT f.id, f.url, f.canonical_feed_url, f.site_url, f.title, f.description,
                            f.folder, f.fetch_interval_min, f.fetch_full_text, f.enabled,
                            f.etag, f.last_modified, f.last_fetched_at, f.last_success_at,
                            f.last_error, f.consecutive_errors,
                            (SELECT COUNT(DISTINCT fe.article_id)
                             FROM feed_entries fe
                             JOIN articles a ON a.id = fe.article_id
                             WHERE fe.feed_id = f.id AND a.is_stress = 0 AND a.trashed_at IS NULL) AS article_count,
                            f.created_at, f.updated_at, f.etag_source_url
                     FROM feeds f
                     ORDER BY f.folder ASC, f.title COLLATE NOCASE ASC, f.created_at ASC",
                )
                .map_err(|e| format!("Prepare list_feeds failed: {e}"))?;

            let rows = stmt
                .query_map([], map_feed_record_row)
                .map_err(|e| format!("Query list_feeds failed: {e}"))?;

            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| format!("Map feed row failed: {e}"))?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_feed_record(&self, id: String) -> Result<Option<FeedRecord>, String> {
        self.run_read(move |conn| load_feed_record_conn(conn, &id))
            .await
    }

    pub async fn find_feed_by_canonical_url(
        &self,
        canonical_feed_url: String,
    ) -> Result<Option<FeedItem>, String> {
        self.run_read(move |conn| {
            conn.query_row(
                "SELECT f.id, f.url, f.canonical_feed_url, f.site_url, f.title, f.description,
                        f.folder, f.fetch_interval_min, f.fetch_full_text, f.enabled,
                        f.etag, f.last_modified, f.last_fetched_at, f.last_success_at,
                        f.last_error, f.consecutive_errors,
                        (SELECT COUNT(DISTINCT fe.article_id)
                         FROM feed_entries fe
                         JOIN articles a ON a.id = fe.article_id
                         WHERE fe.feed_id = f.id AND a.is_stress = 0 AND a.trashed_at IS NULL) AS article_count,
                        f.created_at, f.updated_at, f.etag_source_url
                 FROM feeds f
                 WHERE f.canonical_feed_url = ?1",
                params![canonical_feed_url],
                map_feed_record_row,
            )
            .optional()
            .map(|opt| opt.map(|r| r.item))
            .map_err(|e| format!("Lookup feed by canonical_feed_url failed: {e}"))
        })
        .await
    }

    pub async fn create_feed(&self, record: NewFeedRecord) -> Result<(FeedItem, bool), String> {
        let now = Utc::now().timestamp_millis();
        let interval = record.fetch_interval_min.clamp(5, 1440);
        let folder: String = record.folder.trim().chars().take(128).collect();
        let title: String = record.title.trim().chars().take(256).collect();
        let title = if title.is_empty() {
            record.url.chars().take(256).collect()
        } else {
            title
        };
        let description: String = record.description.trim().chars().take(1024).collect();
        let preallocated_id = record.id;

        self.run_write(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| format!("Begin create_feed tx failed: {e}"))?;

            let existing_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM feeds WHERE canonical_feed_url = ?1",
                    params![record.canonical_feed_url],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| format!("Check duplicate feed failed: {e}"))?;

            if let Some(id) = existing_id {
                let existing = load_feed_record_conn(&tx, &id)?
                    .ok_or_else(|| "Existing feed disappeared".to_string())?;
                return Ok((existing.item, true));
            }

            let id = preallocated_id.unwrap_or_else(|| Uuid::new_v4().to_string());
            tx.execute(
                "INSERT INTO feeds (
                    id, url, canonical_feed_url, site_url, title, description, folder,
                    fetch_interval_min, fetch_full_text, enabled,
                    consecutive_errors, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, 0, ?10, ?10)",
                params![
                    id,
                    record.url,
                    record.canonical_feed_url,
                    record.site_url,
                    title,
                    description,
                    folder,
                    interval,
                    if record.fetch_full_text { 1 } else { 0 },
                    now,
                ],
            )
            .map_err(|e| format!("Insert feed failed: {e}"))?;

            let created = load_feed_record_conn(&tx, &id)?
                .ok_or_else(|| "Feed disappeared after insert".to_string())?;
            tx.commit()
                .map_err(|e| format!("Commit create_feed tx failed: {e}"))?;
            Ok((created.item, false))
        })
        .await
    }

    pub async fn update_feed(&self, id: String, patch: UpdateFeedPatch) -> Result<FeedItem, String> {
        let (item, _) = self.update_feed_with_transition(id, patch).await?;
        Ok(item)
    }

    /// Atomically updates a feed and reports whether `fetch_full_text` transitioned `false -> true`.
    pub async fn update_feed_with_transition(
        &self,
        id: String,
        patch: UpdateFeedPatch,
    ) -> Result<(FeedItem, bool), String> {
        let now = Utc::now().timestamp_millis();
        self.run_write(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| format!("Begin update_feed tx failed: {e}"))?;

            let existing = load_feed_record_conn(&tx, &id)?
                .ok_or_else(|| format!("Feed not found: {id}"))?;
            let was_full_text = existing.item.fetch_full_text;

            let new_title = match patch.title {
                Some(t) => {
                    let trimmed: String = t.trim().chars().take(300).collect();
                    if trimmed.is_empty() {
                        return Err("Feed title must not be empty".to_string());
                    }
                    trimmed
                }
                None => existing.item.title,
            };
            let new_folder = match patch.folder {
                Some(f) => f.trim().chars().take(128).collect(),
                None => existing.item.folder,
            };
            let new_interval = patch
                .fetch_interval_min
                .map(|m| m.clamp(5, 1440))
                .unwrap_or(existing.item.fetch_interval_min);
            let new_full_text = patch.fetch_full_text.unwrap_or(existing.item.fetch_full_text);
            let new_enabled = patch.enabled.unwrap_or(existing.item.enabled);

            tx.execute(
                "UPDATE feeds SET
                    title = ?2,
                    folder = ?3,
                    fetch_interval_min = ?4,
                    fetch_full_text = ?5,
                    enabled = ?6,
                    updated_at = ?7
                 WHERE id = ?1",
                params![
                    id,
                    new_title,
                    new_folder,
                    new_interval,
                    if new_full_text { 1 } else { 0 },
                    if new_enabled { 1 } else { 0 },
                    now,
                ],
            )
            .map_err(|e| format!("Update feed failed: {e}"))?;

            let updated = load_feed_record_conn(&tx, &id)?
                .ok_or_else(|| "Feed disappeared after update".to_string())?;
            tx.commit()
                .map_err(|e| format!("Commit update_feed failed: {e}"))?;
            Ok((updated.item, !was_full_text && new_full_text))
        })
        .await
    }

    /// Unsubscribes a feed. Cascades `feed_entries` automatically while preserving all articles & highlights.
    pub async fn delete_feed(&self, id: String) -> Result<bool, String> {
        self.run_write(move |conn| {
            let affected = conn
                .execute("DELETE FROM feeds WHERE id = ?1", params![id])
                .map_err(|e| format!("Delete feed failed: {e}"))?;
            Ok(affected > 0)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_feed_refresh_success(
        &self,
        feed_id: String,
        fetched_at: i64,
        etag: Option<String>,
        last_modified: Option<String>,
        etag_source_url: Option<String>,
        discovered_site_url: Option<String>,
        discovered_description: Option<String>,
        keep_existing_validators: bool,
        require_enabled: bool,
    ) -> Result<(), String> {
        let bound_source_url = if etag.is_some() || last_modified.is_some() {
            etag_source_url
        } else {
            None
        };
        self.run_write(move |conn| {
            let tx=conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e|e.to_string())?;
            let eligible=tx.query_row("SELECT enabled FROM feeds WHERE id=?", [&feed_id], |r|r.get::<_,bool>(0)).optional().map_err(|e|e.to_string())?;
            if eligible.is_none_or(|enabled|require_enabled && !enabled) {return Err("FeedUnavailable".into());}
            let n=if keep_existing_validators {
                tx.execute(
                    "UPDATE feeds SET
                        etag = COALESCE(?2, etag),
                        last_modified = COALESCE(?3, last_modified),
                        etag_source_url = COALESCE(?4, etag_source_url),
                        last_fetched_at = ?5,
                        last_success_at = ?5,
                        last_error = NULL,
                        consecutive_errors = 0,
                        updated_at = ?5
                     WHERE id = ?1",
                    params![feed_id, etag, last_modified, bound_source_url, fetched_at],
                )
                .map_err(|e| format!("Update feed 304 metadata failed: {e}"))?
            } else {
                tx.execute(
                    "UPDATE feeds SET
                        etag = ?2,
                        last_modified = ?3,
                        etag_source_url = ?4,
                        site_url = COALESCE(site_url, ?5),
                        description = CASE WHEN description = '' AND ?6 IS NOT NULL THEN ?6 ELSE description END,
                        last_fetched_at = ?7,
                        last_success_at = ?7,
                        last_error = NULL,
                        consecutive_errors = 0,
                        updated_at = ?7
                     WHERE id = ?1",
                    params![
                        feed_id,
                        etag,
                        last_modified,
                        bound_source_url,
                        discovered_site_url,
                        discovered_description,
                        fetched_at,
                    ],
                )
                .map_err(|e| format!("Update feed success metadata failed: {e}"))?
            };
            if n!=1 {return Err("FeedUnavailable".into())}
            tx.commit().map_err(|e|e.to_string())
        })
        .await
    }

    pub async fn record_feed_refresh_error(
        &self,
        feed_id: String,
        fetched_at: i64,
        error_message: String,
    ) -> Result<(), String> {
        let truncated: String = error_message.trim().chars().take(500).collect();
        self.run_write(move |conn| {
            conn.execute(
                "UPDATE feeds SET
                    last_fetched_at = ?2,
                    last_error = ?3,
                    consecutive_errors = consecutive_errors + 1,
                    updated_at = ?2
                 WHERE id = ?1",
                params![feed_id, fetched_at, truncated],
            )
            .map_err(|e| format!("Update feed error metadata failed: {e}"))?;
            Ok(())
        })
        .await
    }

    pub async fn list_articles(&self, query: ArticleListQuery) -> Result<ArticleListPage, String> {
        self.list_articles_scoped(query, ArticleScope::Visible).await
    }

    async fn list_articles_scoped(
        &self,
        query: ArticleListQuery,
        scope: ArticleScope,
    ) -> Result<ArticleListPage, String> {
        let started = Instant::now();
        let limit = query.limit.unwrap_or(60).clamp(1, 200);
        let status_filter = query.status.unwrap_or_else(|| "inbox".to_string());
        let search_raw = query.search.unwrap_or_default().trim().to_string();
        let tag_filter = query.tag.unwrap_or_default().trim().to_string();
        let feed_id_filter = query.feed_id.unwrap_or_default().trim().to_string();
        let source_type_filter = match query
            .source_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(st) => validate_source_type(st)?.to_string(),
            None => String::new(),
        };
        let only_subscribed_int: i64 = if query.only_subscribed_feeds.unwrap_or(false) {
            1
        } else {
            0
        };
        // Only internal benchmarks can select the synthetic corpus. The legacy
        // excludeStress flag cannot widen IPC access, including false and null.
        let stress_flag = scope as i64;
        let cursor = query.cursor;
        let offset = query.offset.unwrap_or(0).max(0);

        let mut page = self
            .run_read(move |conn| {
                let conn = conn.unchecked_transaction().map_err(|e| e.to_string())?;
                let tag_like = escape_like_pattern(&format!("\"{tag_filter}\""));
                let mut items = Vec::new();
                let total_count: i64;
                let mut next_cursor: Option<ArticleCursor> = None;
                let mut next_offset: Option<i64> = None;

                // CROSS JOIN keeps MATCH as the outer loop instead of scanning the low-selectivity stress index.
                if !search_raw.is_empty() {
                    let fts_q = build_fts_match_query(&search_raw);
                    let force_like =
                        needs_single_cjk_substring_fallback(&search_raw) || fts_q.is_none();

                    let mut fts_total: i64 = 0;
                    if !force_like {
                        let fq = fts_q.as_deref().unwrap();
                        fts_total = conn
                            .query_row(
                                "SELECT COUNT(*)
                                 FROM articles_fts f
                                 CROSS JOIN articles a ON a.rowid = f.rowid
                                 WHERE articles_fts MATCH ?1
                                   AND (?2 = 'all' OR (?2 = 'starred' AND a.is_starred = 1) OR a.status = ?2)
                                   AND (?3 = '' OR a.tags_json LIKE ?4 ESCAPE '\\')
                                   AND (?5 = '' OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id AND fe.feed_id = ?5))
                                   AND (?6 = 0 OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id))
                                   AND (?7 = '' OR a.source_type = ?7)
                                   AND a.is_stress = ?8 AND a.trashed_at IS NULL",
                                params![
                                    fq,
                                    status_filter,
                                    tag_filter,
                                    tag_like,
                                    feed_id_filter,
                                    only_subscribed_int,
                                    source_type_filter,
                                    stress_flag,
                                ],
                                |row| row.get(0),
                            )
                            .map_err(|e| format!("Count FTS articles failed: {e}"))?;

                        if fts_total > 0 {
                            let mut stmt = conn
                                .prepare(
                                    "SELECT a.id, a.canonical_url, a.original_url, a.title, a.author, a.site_name,
                                            a.published_at, a.clipped_at, a.updated_at, a.status, a.source_type,
                                            a.excerpt, a.word_count, a.reading_time_min, a.tags_json,
                                            a.lead_image_hash, a.is_starred, a.scroll_progress,
                                            (SELECT COUNT(*) FROM highlights h WHERE h.article_id = a.id) AS h_cnt, a.content_revision, a.rowid,a.trash_generation,a.clip_frozen_at,a.media_pinned_at
                                     FROM articles_fts f
                                     CROSS JOIN articles a ON a.rowid = f.rowid
                                     WHERE articles_fts MATCH ?1
                                       AND (?2 = 'all' OR (?2 = 'starred' AND a.is_starred = 1) OR a.status = ?2)
                                       AND (?3 = '' OR a.tags_json LIKE ?4 ESCAPE '\\')
                                       AND (?5 = '' OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id AND fe.feed_id = ?5))
                                       AND (?6 = 0 OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id))
                                       AND (?7 = '' OR a.source_type = ?7)
                                       AND a.is_stress = ?8 AND a.trashed_at IS NULL
                                     ORDER BY bm25(articles_fts, 0.0, 5.0, 2.0, 1.0, 2.0), a.clipped_at DESC, a.id DESC
                                     LIMIT ?9 OFFSET ?10",
                                )
                                .map_err(|e| format!("Prepare FTS search failed: {e}"))?;

                            let rows = stmt
                                .query_map(
                                    params![
                                        fq,
                                        status_filter,
                                        tag_filter,
                                        tag_like,
                                        feed_id_filter,
                                        only_subscribed_int,
                                        source_type_filter,
                                        stress_flag,
                                        limit + 1,
                                        offset,
                                    ],
                                    map_article_summary_row,
                                )
                                .map_err(|e| format!("Run FTS search failed: {e}"))?;

                            for row in rows {
                                items.push(row.map_err(|e| format!("Map article row failed: {e}"))?);
                            }
                        }
                    }

                    if force_like || fts_total == 0 {
                        let like_pat = escape_like_pattern(&search_raw);
                        total_count = conn
                            .query_row(
                                "SELECT COUNT(*)
                                 FROM articles a
                                 WHERE (
                                     a.title LIKE ?1 ESCAPE '\\'
                                     OR a.excerpt LIKE ?1 ESCAPE '\\'
                                     OR a.content_markdown LIKE ?1 ESCAPE '\\'
                                     OR COALESCE(a.author, '') LIKE ?1 ESCAPE '\\'
                                 )
                                   AND (?2 = 'all' OR (?2 = 'starred' AND a.is_starred = 1) OR a.status = ?2)
                                   AND (?3 = '' OR a.tags_json LIKE ?4 ESCAPE '\\')
                                   AND (?5 = '' OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id AND fe.feed_id = ?5))
                                   AND (?6 = 0 OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id))
                                   AND (?7 = '' OR a.source_type = ?7)
                                   AND a.is_stress = ?8 AND a.trashed_at IS NULL",
                                params![
                                    like_pat,
                                    status_filter,
                                    tag_filter,
                                    tag_like,
                                    feed_id_filter,
                                    only_subscribed_int,
                                    source_type_filter,
                                    stress_flag,
                                ],
                                |row| row.get(0),
                            )
                            .map_err(|e| format!("Count LIKE articles failed: {e}"))?;

                        let mut stmt = conn
                            .prepare(
                                "SELECT a.id, a.canonical_url, a.original_url, a.title, a.author, a.site_name,
                                        a.published_at, a.clipped_at, a.updated_at, a.status, a.source_type,
                                        a.excerpt, a.word_count, a.reading_time_min, a.tags_json,
                                        a.lead_image_hash, a.is_starred, a.scroll_progress,
                                        (SELECT COUNT(*) FROM highlights h WHERE h.article_id = a.id) AS h_cnt, a.content_revision, a.rowid,a.trash_generation,a.clip_frozen_at,a.media_pinned_at
                                 FROM articles a
                                 WHERE (
                                     a.title LIKE ?1 ESCAPE '\\'
                                     OR a.excerpt LIKE ?1 ESCAPE '\\'
                                     OR a.content_markdown LIKE ?1 ESCAPE '\\'
                                     OR COALESCE(a.author, '') LIKE ?1 ESCAPE '\\'
                                 )
                                   AND (?2 = 'all' OR (?2 = 'starred' AND a.is_starred = 1) OR a.status = ?2)
                                   AND (?3 = '' OR a.tags_json LIKE ?4 ESCAPE '\\')
                                   AND (?5 = '' OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id AND fe.feed_id = ?5))
                                   AND (?6 = 0 OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id))
                                   AND (?7 = '' OR a.source_type = ?7)
                                   AND a.is_stress = ?8 AND a.trashed_at IS NULL
                                 ORDER BY a.clipped_at DESC, a.id DESC
                                 LIMIT ?9 OFFSET ?10",
                            )
                            .map_err(|e| format!("Prepare LIKE search failed: {e}"))?;

                        let rows = stmt
                            .query_map(
                                params![
                                    like_pat,
                                    status_filter,
                                    tag_filter,
                                    tag_like,
                                    feed_id_filter,
                                    only_subscribed_int,
                                    source_type_filter,
                                    stress_flag,
                                    limit + 1,
                                    offset,
                                ],
                                map_article_summary_row,
                            )
                            .map_err(|e| format!("Run LIKE search failed: {e}"))?;

                        items.clear();
                        for row in rows {
                            items.push(row.map_err(|e| format!("Map article row failed: {e}"))?);
                        }
                    } else {
                        total_count = fts_total;
                    }

                    if items.len() > limit as usize {
                        items.truncate(limit as usize);
                        next_offset = Some(offset + limit);
                    }
                } else {
                    total_count = conn
                        .query_row(
                            "SELECT COUNT(*) FROM articles a
                             WHERE (?1 = 'all' OR (?1 = 'starred' AND a.is_starred = 1) OR a.status = ?1)
                               AND (?2 = '' OR a.tags_json LIKE ?3 ESCAPE '\\')
                               AND (?4 = '' OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id AND fe.feed_id = ?4))
                               AND (?5 = 0 OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id))
                               AND (?6 = '' OR a.source_type = ?6)
                               AND a.is_stress = ?7 AND a.trashed_at IS NULL",
                            params![
                                status_filter,
                                tag_filter,
                                tag_like,
                                feed_id_filter,
                                only_subscribed_int,
                                source_type_filter,
                                stress_flag,
                            ],
                            |row| row.get(0),
                        )
                        .map_err(|e| format!("Count articles failed: {e}"))?;

                    let (c_ts, c_id) = match cursor {
                        Some(ref c) => (Some(c.clipped_at), Some(c.id.as_str())),
                        None => (None, None),
                    };

                    let mut stmt = conn
                        .prepare(
                            "SELECT a.id, a.canonical_url, a.original_url, a.title, a.author, a.site_name,
                                    a.published_at, a.clipped_at, a.updated_at, a.status, a.source_type,
                                    a.excerpt, a.word_count, a.reading_time_min, a.tags_json,
                                    a.lead_image_hash, a.is_starred, a.scroll_progress,
                                    (SELECT COUNT(*) FROM highlights h WHERE h.article_id = a.id) AS h_cnt, a.content_revision, a.rowid,a.trash_generation,a.clip_frozen_at,a.media_pinned_at
                             FROM articles a
                             WHERE (?1 = 'all' OR (?1 = 'starred' AND a.is_starred = 1) OR a.status = ?1)
                               AND (?2 = '' OR a.tags_json LIKE ?3 ESCAPE '\\')
                               AND (?4 = '' OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id AND fe.feed_id = ?4))
                               AND (?5 = 0 OR EXISTS (SELECT 1 FROM feed_entries fe WHERE fe.article_id = a.id))
                               AND (?6 = '' OR a.source_type = ?6)
                               AND a.is_stress = ?7 AND a.trashed_at IS NULL
                               AND (?8 IS NULL OR a.clipped_at < ?8 OR (a.clipped_at = ?8 AND a.id < ?9))
                             ORDER BY a.clipped_at DESC, a.id DESC
                             LIMIT ?10",
                        )
                        .map_err(|e| format!("Prepare list articles failed: {e}"))?;

                    let rows = stmt
                        .query_map(
                            params![
                                status_filter,
                                tag_filter,
                                tag_like,
                                feed_id_filter,
                                only_subscribed_int,
                                source_type_filter,
                                stress_flag,
                                c_ts,
                                c_id,
                                limit + 1,
                            ],
                            map_article_summary_row,
                        )
                        .map_err(|e| format!("Run list articles failed: {e}"))?;

                    for row in rows {
                        items.push(row.map_err(|e| format!("Map article row failed: {e}"))?);
                    }

                    if items.len() > limit as usize {
                        items.truncate(limit as usize);
                        if let Some(last) = items.last() {
                            next_cursor = Some(ArticleCursor {
                                clipped_at: last.clipped_at,
                                id: last.id.clone(),
                            });
                        }
                    }
                }

                for item in &mut items {
                    let prefix = if untitled(&item.title) || item.display_excerpt.is_empty() {
                        read_prefix(&conn, item.rowid)?
                    } else { String::new() };
                    project_summary(item, &prefix);
                }
                Ok(ArticleListPage {
                    items,
                    next_cursor,
                    next_offset,
                    total_count,
                    elapsed_ms: 0.0,
                })
            })
            .await?;

        page.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(page)
    }

    pub async fn get_article(&self, id: String) -> Result<Option<ArticleDetail>, String> {
        self.run_read(move |conn| {
            let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
            load_article_detail_conn(&tx, &id)
        })
            .await
    }

    pub async fn update_article(
        &self,
        generation: i64,
        id: String,
        patch: UpdateArticlePatch,
    ) -> Result<ArticleDetail, String> {
        let now = Utc::now().timestamp_millis();
        if let Some(ref s) = patch.status {
            validate_article_status(s)?;
        }

        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin update_article tx failed: {e}"))?;

            active(&tx,&id,generation)?;let existing = load_article_detail_conn(&tx, &id)?
                .ok_or_else(|| format!("Article not found: {id}"))?;
            let rowid = existing.summary.rowid;
            let title_changed = patch
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| t != existing.summary.title)
                .unwrap_or(false);

            let new_title = patch
                .title
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or(existing.summary.title);
            let new_status = patch.status.unwrap_or(existing.summary.status);
            let new_starred = patch.is_starred.unwrap_or(existing.summary.is_starred);
            let tags_changed=patch.tags.as_ref().is_some_and(|t|t!=&existing.summary.tags);
            let new_tags = patch.tags.unwrap_or(existing.summary.tags);
            let tags_json = serde_json::to_string(&new_tags)
                .map_err(|e| format!("Serialize tags failed: {e}"))?;
            let new_progress = patch
                .scroll_progress
                .map(|p| p.clamp(0.0, 1.0))
                .unwrap_or(existing.summary.scroll_progress);

            let mark_edited = if title_changed { 1 } else { 0 };

            tx.execute(
                "UPDATE articles SET
                    status = ?2,
                    is_starred = ?3,
                    tags_json = ?4,
                    scroll_progress = ?5,
                    media_pinned_at=CASE WHEN ?8 THEN coalesce(media_pinned_at,?7) ELSE media_pinned_at END,
                    user_edited = CASE WHEN ?6 != 0 THEN 1 ELSE user_edited END,
                    updated_at = ?7
                 WHERE id = ?1",
                params![
                    id,
                    new_status,
                    if new_starred { 1 } else { 0 },
                    tags_json,
                    new_progress,
                    mark_edited,
                    now, new_starred || title_changed || tags_changed || matches!(new_status.as_str(),"archive"|"library"),
                ],
            )
            .map_err(|e| format!("Update article failed: {e}"))?;

            // Keep FTS5 100% consistent whenever title changes
            if title_changed {
                tx.execute("UPDATE articles SET title=?2 WHERE id=?1 AND is_stress=0 AND trashed_at IS NULL", params![id, new_title])
                    .map_err(|e| e.to_string())?;
                tx.execute("UPDATE articles_fts SET title_tokens=?2 WHERE rowid=?1",
                    params![rowid, tokenize_to_index_string(&new_title)]).map_err(|e| e.to_string())?;
            }

            let updated = load_article_detail_conn(&tx, &id)?
                .ok_or_else(|| "Article missing after update".to_string())?;
            tx.commit().map_err(|e| format!("Commit update failed: {e}"))?;
            Ok(updated)
        })
        .await
    }

    pub async fn create_highlight(
        &self,
        generation: i64,
        input: CreateHighlightInput,
    ) -> Result<HighlightItem, String> {
        let color = validate_highlight_color(&input.color)?.to_string();
        let quote = input.quote.trim().to_string();
        if quote.is_empty() {
            return Err("Highlight quote must not be empty".to_string());
        }
        let note = input.note.unwrap_or_default().trim().to_string();
        let tags: Vec<String> = input
            .tags
            .unwrap_or_default()
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let tags_json = serde_json::to_string(&tags).map_err(|e| format!("Tags JSON error: {e}"))?;
        let now = Utc::now().timestamp_millis();
        let id = Uuid::new_v4().to_string();
        if let Some(raw_end_p) = input.end_paragraph_index {
            if raw_end_p < input.paragraph_index {
                return Err("高亮选区范围无效".to_string());
            }
        }
        let end_paragraph_index = input.end_paragraph_index.unwrap_or(input.paragraph_index);
        if input.paragraph_index < 0
            || end_paragraph_index < 0
            || input.start_offset < 0
            || input.end_offset < 0
            || (input.paragraph_index == end_paragraph_index
                && input.end_offset <= input.start_offset)
        {
            return Err("高亮选区范围无效".to_string());
        }
        let expected_content_revision = input
            .expected_content_revision
            .ok_or("ExpectedContentRevisionRequired")?;

        let quote_tokens = tokenize_to_index_string(&quote);
        let note_tokens = tokenize_to_index_string(&note);

        self.run_write(move |conn| {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(|e| format!("Begin highlight tx failed: {e}"))?;
            active(&tx,&input.article_id,generation)?;
            let current_rev: Option<i64> = tx
                .query_row(
                    "SELECT content_revision FROM articles WHERE id = ?1 AND is_stress=0 AND trashed_at IS NULL",
                    params![input.article_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| format!("Check article content_revision failed: {e}"))?;

            let current_rev = current_rev
                .ok_or_else(|| format!("Article not found: {}", input.article_id))?;

            {
                if current_rev != expected_content_revision {
                    return Err("文章正文已更新，请重新划词后创建高亮".to_string());
                }
            }

            tx.execute("UPDATE articles SET media_pinned_at=coalesce(media_pinned_at,?2) WHERE id=?1",params![input.article_id,now]).map_err(|e|e.to_string())?;
            let has_overlap: bool = tx
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM highlights
                        WHERE article_id = ?1
                          AND NOT (end_paragraph_index < ?2 OR (end_paragraph_index = ?2 AND end_offset <= ?3))
                          AND NOT (paragraph_index > ?4 OR (paragraph_index = ?4 AND start_offset >= ?5))
                    )",
                    params![
                        input.article_id,
                        input.paragraph_index,
                        input.start_offset,
                        end_paragraph_index,
                        input.end_offset,
                    ],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(|e| format!("Check highlight overlap failed: {e}"))?
                != 0;
            if has_overlap {
                return Err("该选区与已有高亮重叠，请直接点击原高亮切换颜色或编辑批注".to_string());
            }

            tx.execute(
                "INSERT INTO highlights (
                    id, article_id, color, quote, prefix, suffix,
                    paragraph_index, end_paragraph_index, start_offset, end_offset,
                    note, tags_json, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
                params![
                    id,
                    input.article_id,
                    color,
                    quote,
                    input.prefix,
                    input.suffix,
                    input.paragraph_index,
                    end_paragraph_index,
                    input.start_offset,
                    input.end_offset,
                    note,
                    tags_json,
                    now,
                ],
            )
            .map_err(|e| format!("Insert highlight failed: {e}"))?;
            let rowid = tx.last_insert_rowid();

            tx.execute(
                "INSERT INTO highlights_fts (rowid, highlight_id, article_id, quote_tokens, note_tokens)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![rowid, id, input.article_id, quote_tokens, note_tokens],
            )
            .map_err(|e| format!("Insert highlights_fts failed: {e}"))?;

            let mut item = load_highlight_conn(&tx, &id)?
                .ok_or_else(|| "Highlight missing after insert".to_string())?;
            tx.commit().map_err(|e| format!("Commit highlight failed: {e}"))?;
            project_saved_highlight(conn, &mut item);
            Ok(item)
        })
        .await
    }

    pub async fn update_highlight(
        &self,
        generation: i64,
        input: UpdateHighlightInput,
    ) -> Result<HighlightItem, String> {
        let now = Utc::now().timestamp_millis();
        if let Some(ref c) = input.color {
            validate_highlight_color(c)?;
        }

        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin update highlight tx failed: {e}"))?;
            if !lifecycle::check_highlight(&tx, &input.id, generation)? {
                return Err("NotFound".into());
            }
            let existing = load_highlight_conn(&tx, &input.id)?
                .ok_or_else(|| format!("Highlight not found: {}", input.id))?;
            let rowid: i64 = tx
                .query_row("SELECT rowid FROM highlights WHERE id = ?1 AND EXISTS (SELECT 1 FROM articles WHERE id=highlights.article_id AND is_stress=0 AND trashed_at IS NULL)", params![input.id], |r| {
                    r.get(0)
                })
                .map_err(|e| format!("Lookup highlight rowid failed: {e}"))?;

            let color = input.color.unwrap_or(existing.color);
            let note = input.note.map(|n| n.trim().to_string()).unwrap_or(existing.note);
            let tags = input.tags.unwrap_or(existing.tags);
            let tags_json = serde_json::to_string(&tags).map_err(|e| format!("Tags error: {e}"))?;

            tx.execute(
                "UPDATE highlights SET color = ?2, note = ?3, tags_json = ?4, updated_at = ?5 WHERE id = ?1",
                params![input.id, color, note, tags_json, now],
            )
            .map_err(|e| format!("Update highlight failed: {e}"))?;

            let quote_tokens = tokenize_to_index_string(&existing.quote);
            let note_tokens = tokenize_to_index_string(&note);
            tx.execute("DELETE FROM highlights_fts WHERE rowid = ?1", params![rowid])
                .map_err(|e| format!("Delete highlights_fts failed: {e}"))?;
            tx.execute(
                "INSERT INTO highlights_fts (rowid, highlight_id, article_id, quote_tokens, note_tokens)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![rowid, input.id, existing.article_id, quote_tokens, note_tokens],
            )
            .map_err(|e| format!("Reindex highlights_fts failed: {e}"))?;

            let mut updated = load_highlight_conn(&tx, &input.id)?
                .ok_or_else(|| "Highlight missing after update".to_string())?;
            tx.commit().map_err(|e| format!("Commit update highlight failed: {e}"))?;
            project_saved_highlight(conn, &mut updated);
            Ok(updated)
        })
        .await
    }

    pub async fn delete_highlight(&self, generation: i64, id: String) -> Result<bool, String> {
        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| format!("Begin del hl tx failed: {e}"))?;
            // false means NotFound, never emit a successful deletion for it.
            if !lifecycle::check_highlight(&tx, &id, generation)? {
                return Ok(false);
            }
            tx.execute("DELETE FROM highlights_fts WHERE rowid IN (SELECT rowid FROM highlights WHERE id = ?1 AND EXISTS (SELECT 1 FROM articles WHERE id=highlights.article_id AND is_stress=0 AND trashed_at IS NULL))", params![id])
                .map_err(|e| format!("Delete highlights_fts failed: {e}"))?;
            let affected = tx
                .execute("DELETE FROM highlights WHERE id = ?1 AND EXISTS (SELECT 1 FROM articles WHERE id=highlights.article_id AND is_stress=0 AND trashed_at IS NULL)", params![id])
                .map_err(|e| format!("Delete highlight failed: {e}"))?;
            tx.commit().map_err(|e| format!("Commit del hl failed: {e}"))?;
            Ok(affected > 0)
        })
        .await
    }

    pub async fn list_highlights(&self, query: HighlightListQuery) -> Result<HighlightListPage, String> {
        let started = Instant::now();
        let limit = query.limit.unwrap_or(200).clamp(1, 2000);
        let offset = query.offset.unwrap_or(0).max(0);
        let article_id = query.article_id.unwrap_or_default();
        let color = query.color.unwrap_or_else(|| "all".to_string());
        let search_raw = query.search.unwrap_or_default().trim().to_string();

        let mut page = self
            .run_read(move |conn| {
                let conn = conn.unchecked_transaction().map_err(|e| e.to_string())?;
                let mut items = Vec::new();
                let total_count: i64;

                // CROSS JOIN keeps MATCH as the outer loop instead of scanning the low-selectivity stress index.
                if !search_raw.is_empty() {
                    let fts_q = build_fts_match_query(&search_raw);
                    let force_like =
                        needs_single_cjk_substring_fallback(&search_raw) || fts_q.is_none();

                    let mut fts_total: i64 = 0;
                    if !force_like {
                        let fq = fts_q.as_deref().unwrap();
                        fts_total = conn
                            .query_row(
                                "SELECT COUNT(*)
                                 FROM highlights_fts f
                                 CROSS JOIN highlights h ON h.rowid = f.rowid
                                 JOIN articles a ON a.id=h.article_id AND a.is_stress=0 AND a.trashed_at IS NULL
                                 WHERE highlights_fts MATCH ?1
                                   AND (?2 = '' OR h.article_id = ?2)
                                   AND (?3 = 'all' OR h.color = ?3)",
                                params![fq, article_id, color],
                                |row| row.get(0),
                            )
                            .map_err(|e| format!("Count highlight FTS failed: {e}"))?;

                        if fts_total > 0 {
                            let mut stmt = conn
                                .prepare(
                                    "SELECT h.id, h.article_id, a.title, a.original_url, h.color, h.quote,
                                            h.prefix, h.suffix, h.paragraph_index, h.end_paragraph_index,
                                            h.start_offset, h.end_offset, h.note, h.tags_json,
                                            h.created_at, h.updated_at, a.rowid,a.trash_generation
                                     FROM highlights_fts f
                                     CROSS JOIN highlights h ON h.rowid = f.rowid
                                     JOIN articles a ON a.id = h.article_id AND a.is_stress=0 AND a.trashed_at IS NULL
                                     WHERE highlights_fts MATCH ?1
                                       AND (?2 = '' OR h.article_id = ?2)
                                       AND (?3 = 'all' OR h.color = ?3)
                                     ORDER BY h.created_at DESC, h.id DESC
                                     LIMIT ?4 OFFSET ?5",
                                )
                                .map_err(|e| format!("Prepare highlight FTS failed: {e}"))?;

                            let rows = stmt
                                .query_map(
                                    params![fq, article_id, color, limit + 1, offset],
                                    map_highlight_row,
                                )
                                .map_err(|e| format!("Run highlight FTS failed: {e}"))?;
                            for r in rows {
                                items.push(r.map_err(|e| format!("Map highlight failed: {e}"))?);
                            }
                        }
                    }

                    if force_like || fts_total == 0 {
                        let pat = escape_like_pattern(&search_raw);
                        total_count = conn
                            .query_row(
                                "SELECT COUNT(*)
                                 FROM highlights h
                                 JOIN articles a ON a.id = h.article_id AND a.is_stress=0 AND a.trashed_at IS NULL
                                 WHERE (
                                     h.quote LIKE ?1 ESCAPE '\\'
                                     OR h.note LIKE ?1 ESCAPE '\\'
                                     OR COALESCE(a.title, '') LIKE ?1 ESCAPE '\\'
                                 )
                                   AND (?2 = '' OR h.article_id = ?2)
                                   AND (?3 = 'all' OR h.color = ?3)",
                                params![pat, article_id, color],
                                |row| row.get(0),
                            )
                            .map_err(|e| format!("Count highlight LIKE failed: {e}"))?;

                        let mut stmt = conn
                            .prepare(
                                "SELECT h.id, h.article_id, a.title, a.original_url, h.color, h.quote,
                                        h.prefix, h.suffix, h.paragraph_index, h.end_paragraph_index,
                                        h.start_offset, h.end_offset, h.note, h.tags_json,
                                        h.created_at, h.updated_at, a.rowid,a.trash_generation
                                 FROM highlights h
                                 JOIN articles a ON a.id = h.article_id AND a.is_stress=0 AND a.trashed_at IS NULL
                                 WHERE (
                                     h.quote LIKE ?1 ESCAPE '\\'
                                     OR h.note LIKE ?1 ESCAPE '\\'
                                     OR COALESCE(a.title, '') LIKE ?1 ESCAPE '\\'
                                 )
                                   AND (?2 = '' OR h.article_id = ?2)
                                   AND (?3 = 'all' OR h.color = ?3)
                                 ORDER BY h.created_at DESC, h.id DESC
                                 LIMIT ?4 OFFSET ?5",
                            )
                            .map_err(|e| format!("Prepare highlight LIKE failed: {e}"))?;

                        items.clear();
                        let rows = stmt
                            .query_map(
                                params![pat, article_id, color, limit + 1, offset],
                                map_highlight_row,
                            )
                            .map_err(|e| format!("Run highlight LIKE failed: {e}"))?;
                        for r in rows {
                            items.push(r.map_err(|e| format!("Map highlight failed: {e}"))?);
                        }
                    } else {
                        total_count = fts_total;
                    }
                } else {
                    total_count = conn
                        .query_row(
                            "SELECT COUNT(*) FROM highlights h
                             JOIN articles a ON a.id=h.article_id AND a.is_stress=0 AND a.trashed_at IS NULL
                             WHERE (?1 = '' OR h.article_id = ?1)
                               AND (?2 = 'all' OR h.color = ?2)",
                            params![article_id, color],
                            |row| row.get(0),
                        )
                        .map_err(|e| format!("Count highlights failed: {e}"))?;

                    let order_clause = if article_id.is_empty() {
                        "ORDER BY h.created_at DESC, h.id DESC"
                    } else {
                        "ORDER BY h.paragraph_index ASC, h.start_offset ASC, h.id ASC"
                    };

                    let sql = format!(
                        "SELECT h.id, h.article_id, a.title, a.original_url, h.color, h.quote,
                                h.prefix, h.suffix, h.paragraph_index, h.end_paragraph_index,
                                h.start_offset, h.end_offset, h.note, h.tags_json,
                                h.created_at, h.updated_at, a.rowid,a.trash_generation
                         FROM highlights h
                         JOIN articles a ON a.id = h.article_id AND a.is_stress=0 AND a.trashed_at IS NULL
                         WHERE (?1 = '' OR h.article_id = ?1)
                           AND (?2 = 'all' OR h.color = ?2)
                         {order_clause}
                         LIMIT ?3 OFFSET ?4"
                    );

                    let mut stmt = conn
                        .prepare(&sql)
                        .map_err(|e| format!("Prepare list highlights failed: {e}"))?;
                    let rows = stmt
                        .query_map(
                            params![article_id, color, limit + 1, offset],
                            map_highlight_row,
                        )
                        .map_err(|e| format!("Run list highlights failed: {e}"))?;
                    for r in rows {
                        items.push(r.map_err(|e| format!("Map highlight failed: {e}"))?);
                    }
                }

                let has_more = items.len() > limit as usize;
                if has_more {
                    items.truncate(limit as usize);
                }

                project_highlights(&conn, &mut items)?;
                Ok(HighlightListPage {
                    items,
                    total_count,
                    has_more,
                    elapsed_ms: 0.0,
                })
            })
            .await?;

        page.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        Ok(page)
    }

    fn settings_json(conn: &Connection) -> Result<serde_json::Value, String> {
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM settings WHERE key='reader_settings'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let value: serde_json::Value = match raw {
            Some(raw) => serde_json::from_str(&raw),
            None => serde_json::to_value(ReaderSettings::default()),
        }
        .map_err(|_| "阅读设置格式有误，已保留原设置".to_string())?;
        if !value.is_object() {
            return Err("阅读设置必须是对象".into());
        }
        Ok(value)
    }

    fn validate_settings(value: &serde_json::Value) -> Result<ReaderSettings, String> {
        let parsed: ReaderSettings =
            serde_json::from_value(value.clone()).map_err(|_| "阅读设置格式有误".to_string())?;
        if !matches!(parsed.theme.as_str(), "warm" | "paper" | "stone" | "ink")
            || !matches!(
                parsed.font_family.as_str(),
                "serif" | "kai" | "sans" | "mono-editorial"
            )
            || !(14..=24).contains(&parsed.font_size)
            || !(1.4..=2.2).contains(&parsed.line_height)
            || !(560..=860).contains(&parsed.content_width)
        {
            return Err("阅读设置超出可选范围".into());
        }
        Ok(parsed)
    }

    pub async fn get_settings(&self) -> Result<ReaderSettings, String> {
        self.run_read(|conn| Self::validate_settings(&Self::settings_json(conn)?))
            .await
    }

    pub async fn update_settings(
        &self,
        patch: serde_json::Value,
    ) -> Result<ReaderSettings, String> {
        self.run_write(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
            let mut raw = Self::settings_json(&tx)?;
            Self::validate_settings(&raw)?;
            for (k, v) in patch.as_object().ok_or("阅读设置必须是对象")? {
                if !matches!(
                    k.as_str(),
                    "theme"
                        | "fontFamily"
                        | "fontSize"
                        | "contentWidth"
                        | "lineHeight"
                        | "paperGrain"
                        | "showMarginNotes"
                ) {
                    return Err("不支持修改此设置".into());
                }
                raw[k] = v.clone();
            }
            let parsed = Self::validate_settings(&raw)?;
            tx.execute(
                "INSERT OR REPLACE INTO settings (key,value_json) VALUES ('reader_settings',?1)",
                [raw.to_string()],
            )
            .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())?;
            Ok(parsed)
        })
        .await
    }

    pub async fn can_read_media(&self, sha: String) -> Result<bool, String> {
        self.run_read(move |conn| {
            conn.prepare_cached(MEDIA_ACCESS_SQL)
                .and_then(|mut stmt| stmt.query_row([sha], |r| r.get(0)))
                .map_err(|e| e.to_string())
        })
        .await
    }

    /// Seeds the Week 1 stress dataset cleanly isolated by internal `is_stress = 1` flag.
    /// Cleans up prior stress rows & orphan files BEFORE generating new synthetic images so
    /// seeding twice in a row never removes freshly generated files.
    #[cfg(any(test, debug_assertions))]
    pub async fn seed_stress_dataset(&self) -> Result<StressSeedResult, String> {
        let started = Instant::now();
        let media_root = self.inner.media_root.clone();

        // Step 1: Clean up old stress rows and prune orphan media DB rows (disk files reclaimed at startup)
        let _ = self.run_write(cleanup_stress_rows_conn).await?;

        // Step 2: Generate 30 fresh synthetic editorial images cleanly
        let images = tokio::task::spawn_blocking(move || -> Result<Vec<CachedMedia>, String> {
            let mut list = Vec::with_capacity(30);
            for i in 0..30 {
                list.push(generate_synthetic_stress_image(&media_root, i)?);
            }
            Ok(list)
        })
        .await
        .map_err(|e| format!("Synthetic image generation join error: {e}"))??;

        let images_count = images.len();

        let (long_id, articles_created, highlights_created) = self
            .run_write(move |conn| {
                let now = Utc::now().timestamp_millis();
                let long_article_id = Uuid::new_v4().to_string();

                let mut md = String::with_capacity(68_000);
                // Block 0: H1
                md.push_str("# Kuu 长文性能压测标本：本地优先阅读器、禅意排版与 SQLite FTS5 深度架构\n\n");
                // Block 1: Blockquote (nested <p> is skipped by markdownRenderer)
                md.push_str("> 本篇为 Week 1 WKWebView 实机压测标本，包含约五万字中英文混排长文、30 张本地高清插图、代码块、表格、KaTeX 数学公式与 100 条精确锚定高亮批注。\n\n");

                let paragraph_templates = [
                    (
                        "在信息过载的时代，真正昂贵的不是获取文章的速度，而是把注意力重新归于平静的能力。本地优先（Local-first）软件将订阅源的洪流隔离在暂存箱之外，让知识库保持如宣纸留白般的清净。每当我们在 macOS 触控板上轻推页面，16.67 毫秒的帧预算内若无多余重绘，阅读便自然进入心流状态。",
                        "真正昂贵的不是获取文章的速度，而是把注意力重新归于平静的能力",
                    ),
                    (
                        "从底层渲染架构来看，将正文文档流与右侧批注栏放进同一个滚动容器，可以让 WebKit 的合成线程锁步推进文字与批注，彻底告别 JavaScript 监听 scroll 事件导致的半拍滞后。配合 CSS Custom Highlight API（CSS.highlights），我们无需向正文 DOM 注入零碎的 mark 节点，从而稳定保留跨段落选区与原汁原味的排版结构。",
                        "将正文文档流与右侧批注栏放进同一个滚动容器",
                    ),
                    (
                        "在数据持久层，SQLite WAL 模式配合单写入队列与只读连接池，可以在后台并发拉取一百个 RSS 与 RSSHub 订阅源的同时，保持前台阅读查询的极低尾延迟。通过统一的 jieba-rs 中文分词策略，无论是检索“邸报”“高亮”这样的双字词，还是“Tauri”“Defuddle”这样的英文术语，都能在毫秒级内给出准确命中。",
                        "SQLite WAL 模式配合单写入队列与只读连接池",
                    ),
                    (
                        "关于图片资产治理，一张四千乘三千像素的高清原图按 RGBA 完整解码会占用约 45.8 MiB 内存。如果直接把三十张原图塞进阅读器，哪怕最轻量的原生壳也会承受显著内存压力。因此 Kuu 在缓存期剥离全部 EXIF 元数据并生成阅读预览图，仅在点击灯箱查看原图或同步到 Obsidian 时通过本地 PicGo 接口批量上传图床。",
                        "在缓存期剥离全部 EXIF 元数据并生成阅读预览图",
                    ),
                ];

                let mut highlight_anchors: Vec<(i64, i64, i64, String, String)> =
                    Vec::with_capacity(100);
                let mut block_idx: i64 = 2; // 0 = H1, 1 = blockquote

                for sec in 0..30 {
                    // H2 -> block_idx
                    md.push_str(&format!("\n## 第 {:02} 节 · 本地阅读架构与流畅度剖析\n\n", sec + 1));
                    block_idx += 1;

                    // Image paragraph (<p><img ...></p>) -> block_idx
                    let img = &images[sec];
                    md.push_str(&format!(
                        "![压测插图 {:02}：纸感留白视觉样本]({})\n\n",
                        sec + 1,
                        img.original_url
                    ));
                    block_idx += 1;

                    for p in 0..8 {
                        let (base_text, base_quote) =
                            paragraph_templates[(sec + p) % paragraph_templates.len()];
                        let unique_marker = format!(
                            "【样本段落 S{:02}-P{:02}】{} 本段同时校验中文标点挤压、行宽呼吸感以及在高密度标注下的点击命中精度（帧预算阈值 $T_{{frame}} = \\frac{{1000}}{{60}} \\approx 16.67\\text{{ms}}$）。",
                            sec + 1,
                            p + 1,
                            base_text
                        );
                        md.push_str(&unique_marker);
                        md.push_str("\n\n");

                        // Guaranteed 100/100 verbatim quote with exact UTF-16 offset inside this block_idx!
                        if highlight_anchors.len() < 100 && p < 4 {
                            let quote = if p % 2 == 0 {
                                format!("样本段落 S{:02}-P{:02}", sec + 1, p + 1)
                            } else {
                                base_quote.to_string()
                            };
                            let byte_pos = unique_marker
                                .find(&quote)
                                .expect("Stress highlight quote must exist verbatim in paragraph");
                            let start_utf16 = unique_marker[..byte_pos].encode_utf16().count() as i64;
                            let end_utf16 = start_utf16 + quote.encode_utf16().count() as i64;
                            let note = if highlight_anchors.len().is_multiple_of(3) {
                                format!(
                                    "批注 #{}：验证零滞后锁步排版（Section {}）",
                                    highlight_anchors.len() + 1,
                                    sec + 1
                                )
                            } else {
                                String::new()
                            };
                            highlight_anchors.push((block_idx, start_utf16, end_utf16, quote, note));
                        }
                        block_idx += 1;
                    }

                    if sec % 5 == 0 {
                        // <pre> -> block_idx
                        md.push_str("```rust\n// SQLite 单写入队列 + 批处理事务示例\nfn commit_batch(count: usize) {\n    println!(\"committed {} rss entries smoothly\", count);\n}\n```\n\n");
                        block_idx += 1;

                        // <table> -> block_idx
                        md.push_str("| 指标 | 目标基线 | 架构保障 |\n| --- | --- | --- |\n| 热唤醒 P95 | <= 100ms | 隐藏窗口延迟卸载重型缓存 |\n| FTS5 检索 P95 | <= 100ms | WAL + 统一 jieba 分词 |\n\n");
                        block_idx += 1;
                    }
                }

                let (word_count, reading_time_min) = estimate_reading_stats(&md);
                let tags_json = serde_json::to_string(&vec!["压测标本", "架构"]).unwrap();

                {
                    let tx = conn.transaction().map_err(|e| format!("Stress tx1 failed: {e}"))?;
                    for img in &images {
                        tx.execute(
                            "INSERT OR IGNORE INTO media_assets (
                                sha256, original_url, mime_type, byte_size, width, height,
                                original_rel_path, preview_rel_path, created_at
                            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                            params![
                                img.sha256,
                                img.original_url,
                                img.mime_type,
                                img.byte_size,
                                img.width as i64,
                                img.height as i64,
                                img.original_rel_path,
                                img.preview_rel_path,
                                now,
                            ],
                        )
                        .map_err(|e| format!("Insert stress media failed: {e}"))?;
                    }

                    let title = "Kuu 长文性能压测标本（5万字 · 100高亮 · 30图）";
                    let excerpt = "Week 1 WKWebView 压测标本：五万字中英文长文、30 张本地高清缓存图、代码块、表格、KaTeX 公式与 100 条精确锚定高亮批注。";
                    tx.execute(
                        "INSERT INTO articles (
                            id, canonical_url, original_url, title, author, site_name, published_at,
                            clipped_at, updated_at, status, source_type, excerpt, content_markdown,
                            content_html, word_count, reading_time_min, tags_json, lead_image_hash,
                            is_starred, scroll_progress, user_edited, is_stress
                        ) VALUES (?1, ?2, ?2, ?3, 'Kuu Bench', 'stress.kuu.local', '2026-12-27',
                                  ?4, ?4, 'inbox', 'manual', ?5, ?6, '', ?7, ?8, ?9, ?10, 1, 0.0, 0, 1)",
                        params![
                            long_article_id,
                            "https://stress.kuu.local/long-article-50k",
                            title,
                            now,
                            excerpt,
                            md,
                            word_count,
                            reading_time_min,
                            tags_json,
                            images[0].sha256,
                        ],
                    )
                    .map_err(|e| format!("Insert long stress article failed: {e}"))?;
                    let long_rowid = tx.last_insert_rowid();

                    for img in &images {
                        tx.execute(
                            "INSERT OR REPLACE INTO article_media (article_id, original_url, sha256) VALUES (?1, ?2, ?3)",
                            params![long_article_id, img.original_url, img.sha256],
                        )
                        .map_err(|e| format!("Link stress media failed: {e}"))?;
                    }

                    let content_tokens = tokenize_to_index_string(&md);
                    rebuild_article_fts_conn(
                        &tx,
                        long_rowid,
                        &long_article_id,
                        title,
                        excerpt,
                        &content_tokens,
                        "Kuu Bench",
                    )?;

                    let colors = ["amber", "sage", "sky", "rose", "lavender"];
                    for (idx, (p_idx, start_off, end_off, quote, note)) in
                        highlight_anchors.iter().enumerate()
                    {
                        let hid = Uuid::new_v4().to_string();
                        let color = colors[idx % colors.len()];
                        tx.execute(
                            "INSERT INTO highlights (
                                id, article_id, color, quote, prefix, suffix,
                                paragraph_index, end_paragraph_index, start_offset, end_offset,
                                note, tags_json, created_at, updated_at
                            ) VALUES (?1, ?2, ?3, ?4, '', '', ?5, ?5, ?6, ?7, ?8, '[]', ?9, ?9)",
                            params![
                                hid,
                                long_article_id,
                                color,
                                quote,
                                p_idx,
                                start_off,
                                end_off,
                                note,
                                now - (idx as i64 * 10),
                            ],
                        )
                        .map_err(|e| format!("Insert stress highlight failed: {e}"))?;
                        let h_rowid = tx.last_insert_rowid();

                        tx.execute(
                            "INSERT INTO highlights_fts (rowid, highlight_id, article_id, quote_tokens, note_tokens)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![
                                h_rowid,
                                hid,
                                long_article_id,
                                tokenize_to_index_string(quote),
                                tokenize_to_index_string(note),
                            ],
                        )
                        .map_err(|e| format!("Index stress highlight failed: {e}"))?;
                    }

                    tx.commit().map_err(|e| format!("Commit stress tx1 failed: {e}"))?;
                }

                let topics = [
                    ("本地优先软件架构设计", "探讨 SQLite WAL、离线阅读、Tauri 2 与数据主权。", "local first sqlite tauri"),
                    ("禅意阅读与数字极简主义", "如何通过信息漏斗减少阅读噪音，找回深度思考。", "zen reading minimalism"),
                    ("邸报风格 RSS 信息流降噪", "按订阅源健康度与关键词规则做每日清账。", "dibao rss hub feed"),
                    ("Obsidian 双链与知识沉淀", "原文归档与独立高亮笔记分离带来的回顾体验提升。", "obsidian highlights backlinks"),
                    ("PicGo 图床自动化与防盗链治理", "微信公众平台图片缓存与按需上传腾讯云 COS 最佳实践。", "picgo tcyun wechat image"),
                ];
                let colors = ["amber", "sage", "sky", "rose", "lavender"];

                let mut total_articles = 1usize;
                let mut total_highlights = highlight_anchors.len();

                for batch_start in (0..4999usize).step_by(500) {
                    let batch_end = (batch_start + 500).min(4999);
                    let tx = conn.transaction().map_err(|e| format!("Bulk stress tx failed: {e}"))?;

                    let mut ins_art = tx
                        .prepare_cached(
                            "INSERT INTO articles (
                                id, canonical_url, original_url, title, author, site_name, published_at,
                                clipped_at, updated_at, status, source_type, excerpt, content_markdown,
                                content_html, word_count, reading_time_min, tags_json, is_starred,
                                scroll_progress, user_edited, is_stress
                            ) VALUES (?1, ?2, ?2, ?3, 'Stress Feed', 'stress.kuu.local', '2026-12-27',
                                      ?4, ?4, 'inbox', 'rss', ?5, ?6, '', 420, 2, '[\"压测\"]', 0, 0.0, 0, 1)",
                        )
                        .map_err(|e| format!("Prep bulk article failed: {e}"))?;

                    let mut ins_fts = tx
                        .prepare_cached(
                            "INSERT INTO articles_fts (rowid, article_id, title_tokens, excerpt_tokens, content_tokens, author_tokens)
                             VALUES (?1, ?2, ?3, ?4, ?5, 'stress feed')",
                        )
                        .map_err(|e| format!("Prep bulk fts failed: {e}"))?;

                    let mut ins_hl = tx
                        .prepare_cached(
                            "INSERT INTO highlights (
                                id, article_id, color, quote, prefix, suffix,
                                paragraph_index, end_paragraph_index, start_offset, end_offset,
                                note, tags_json, created_at, updated_at
                            ) VALUES (?1, ?2, ?3, ?4, '', '', 1, 1, 0, ?5, ?6, '[]', ?7, ?7)",
                        )
                        .map_err(|e| format!("Prep bulk hl failed: {e}"))?;

                    let mut ins_hl_fts = tx
                        .prepare_cached(
                            "INSERT INTO highlights_fts (rowid, highlight_id, article_id, quote_tokens, note_tokens)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                        )
                        .map_err(|e| format!("Prep bulk hl fts failed: {e}"))?;

                    for i in batch_start..batch_end {
                        let (t_base, e_base, kw) = topics[i % topics.len()];
                        let aid = Uuid::new_v4().to_string();
                        let title = format!("{t_base} #{:04}", i + 1);
                        let url = format!("https://stress.kuu.local/item/{:05}", i + 1);
                        let body = format!("# {title}\n\n{e_base}\n\n关键词：{kw}，压测编号 {:04}。", i + 1);
                        let ts = now - ((i as i64 + 1) * 1000);

                        ins_art
                            .execute(params![aid, url, title, ts, e_base, body])
                            .map_err(|e| format!("Bulk insert article failed: {e}"))?;
                        let a_rowid = tx.last_insert_rowid();
                        ins_fts
                            .execute(params![
                                a_rowid,
                                aid,
                                tokenize_to_index_string(&title),
                                tokenize_to_index_string(e_base),
                                format!("{kw} {:04}", i + 1),
                            ])
                            .map_err(|e| format!("Bulk insert fts failed: {e}"))?;
                        total_articles += 1;

                        if total_highlights < 5000 {
                            let hid = Uuid::new_v4().to_string();
                            // Verbatim quote from paragraph 1 (body paragraph `e_base`), exact UTF-16 offset [0, len)
                            let quote = e_base.to_string();
                            let quote_end_utf16 = quote.encode_utf16().count() as i64;
                            let note = if i % 2 == 0 {
                                format!("批注想法 #{:04}：结合 {kw} 值得沉淀进 Obsidian。", i + 1)
                            } else {
                                String::new()
                            };
                            ins_hl
                                .execute(params![
                                    hid,
                                    aid,
                                    colors[i % colors.len()],
                                    quote,
                                    quote_end_utf16,
                                    note,
                                    ts,
                                ])
                                .map_err(|e| format!("Bulk insert hl failed: {e}"))?;
                            let h_rowid = tx.last_insert_rowid();
                            ins_hl_fts
                                .execute(params![
                                    h_rowid,
                                    hid,
                                    aid,
                                    tokenize_to_index_string(&quote),
                                    tokenize_to_index_string(&note),
                                ])
                                .map_err(|e| format!("Bulk insert hl fts failed: {e}"))?;
                            total_highlights += 1;
                        }
                    }

                    drop(ins_art);
                    drop(ins_fts);
                    drop(ins_hl);
                    drop(ins_hl_fts);
                    tx.commit().map_err(|e| format!("Commit bulk stress tx failed: {e}"))?;
                }

                Ok((long_article_id, total_articles, total_highlights))
            })
            .await?;

        Ok(StressSeedResult {
            long_article_id: long_id,
            articles_created,
            highlights_created,
            images_created: images_count,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        })
    }

    #[cfg(any(test, debug_assertions))]
    pub async fn clear_stress_dataset(&self) -> Result<usize, String> {
        let (removed, _) = self.run_write(cleanup_stress_rows_conn).await?;
        Ok(removed)
    }

    /// Runs 50 real production `list_articles` search queries (JOIN + bm25 + highlight counts + totalCount)
    /// and propagates any SQL failure instead of masking errors.
    #[cfg(any(test, debug_assertions))]
    pub async fn run_fts_benchmark(&self) -> Result<FtsBenchResult, String> {
        let queries = [
            "本地优先",
            "高亮",
            "邸报",
            "Obsidian",
            "PicGo",
            "SQLite WAL",
            "Tauri",
            "禅意 阅读",
            "防盗链",
            "图床 腾讯云",
        ];

        let mut latencies_ms = Vec::with_capacity(50);
        let mut total_hits: i64 = 0;

        for _round in 0..5 {
            for q in queries {
                let page = self
                    .list_articles_scoped(ArticleListQuery {
                        status: Some("all".to_string()),
                        search: Some(q.to_string()),
                        tag: None,
                        feed_id: None,
                        source_type: None,
                        only_subscribed_feeds: None,
                        exclude_stress: None,
                        cursor: None,
                        offset: Some(0),
                        limit: Some(50),
                    }, ArticleScope::Stress)
                    .await?;
                latencies_ms.push(page.elapsed_ms);
                total_hits += page.total_count;
            }
        }

        latencies_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = latencies_ms.len();
        let p50 = latencies_ms[n / 2];
        let p95 = latencies_ms[((n as f64) * 0.95).ceil() as usize - 1];
        let max = *latencies_ms.last().unwrap_or(&0.0);

        Ok(FtsBenchResult {
            query_count: n,
            p50_ms: p50,
            p95_ms: p95,
            max_ms: max,
            total_hits,
        })
    }

    /// Spawns 100 independent concurrent producer tasks writing through the real bounded single-writer queue.
    #[cfg(any(test, debug_assertions))]
    pub async fn run_write_burst_benchmark(&self) -> Result<WriteBurstResult, String> {
        let started = Instant::now();
        let batch_ts = Utc::now().timestamp_millis();
        let mut handles = Vec::with_capacity(100);

        for idx in 0..100usize {
            let db = self.clone();
            handles.push(tokio::spawn(async move {
                let t0 = Instant::now();
                let id = Uuid::new_v4().to_string();
                let url = format!("https://stress.kuu.local/burst/{batch_ts}/{idx}");
                let title = format!("后台并发补抓 RSS 条目 #{:03}", idx + 1);
                let body = "模拟 MacBook 休眠唤醒后 100 个并发源通过单写队列依次落盘，校验排队尾延迟。";
                let title_tok = tokenize_to_index_string(&title);
                let body_tok = tokenize_to_index_string(body);

                db.run_write(move |conn| {
                    let tx = conn.transaction().map_err(|e| format!("Burst tx failed: {e}"))?;
                    tx.execute(
                        "INSERT INTO articles (
                            id, canonical_url, original_url, title, author, site_name, published_at,
                            clipped_at, updated_at, status, source_type, excerpt, content_markdown,
                            content_html, word_count, reading_time_min, tags_json, is_starred,
                            scroll_progress, user_edited, is_stress
                        ) VALUES (?1, ?2, ?2, ?3, 'RSS Worker', 'stress.kuu.local', '2026-12-27',
                                  ?4, ?4, 'inbox', 'rss', ?5, ?5, '', 42, 1, '[\"压测\"]', 0, 0.0, 0, 1)",
                        params![id, url, title, batch_ts + idx as i64, body],
                    )
                    .map_err(|e| format!("Burst insert failed: {e}"))?;
                    let rowid = tx.last_insert_rowid();
                    tx.execute(
                        "INSERT INTO articles_fts (rowid, article_id, title_tokens, excerpt_tokens, content_tokens, author_tokens)
                         VALUES (?1, ?2, ?3, ?4, ?4, 'rss worker')",
                        params![rowid, id, title_tok, body_tok],
                    )
                    .map_err(|e| format!("Burst fts failed: {e}"))?;
                    tx.commit().map_err(|e| format!("Burst commit failed: {e}"))?;
                    Ok(())
                })
                .await?;
                Ok::<f64, String>(t0.elapsed().as_secs_f64() * 1000.0)
            }));
        }

        let mut per_write_ms = Vec::with_capacity(100);
        for h in handles {
            let ms = h
                .await
                .map_err(|e| format!("Burst task join failed: {e}"))??;
            per_write_ms.push(ms);
        }

        per_write_ms.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = per_write_ms.len();
        let p95 = per_write_ms[((n as f64) * 0.95).ceil() as usize - 1];
        let max = *per_write_ms.last().unwrap_or(&0.0);

        Ok(WriteBurstResult {
            inserted_count: n,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            p95_write_ms: p95,
            max_write_ms: max,
        })
    }
}

// Reserve the first choice while it is pending. Once exhausted, prefer
// the earliest cached candidate, re-evaluating on each later arrival.
fn refresh_ordered_cover(tx: &Connection, id: &str, revision: i64) -> Result<bool, String> {
    let first: Option<Option<String>> = tx
        .query_row(
            "SELECT m.sha256 FROM article_media_order o
         LEFT JOIN article_media m ON m.article_id=o.article_id AND m.original_url=o.original_url
         LEFT JOIN article_pending_media p ON p.article_id=o.article_id
           AND p.content_revision=o.content_revision AND p.original_url=o.original_url
         WHERE o.article_id=?1 AND o.content_revision=?2
           AND (m.sha256 IS NOT NULL OR (o.position = 0 AND p.attempt_count < ?3))
         ORDER BY o.position LIMIT 1",
            params![id, revision, MAX_MEDIA_RETRY_ATTEMPTS],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("Read ordered cover: {e}"))?;
    let Some(Some(sha)) = first else {
        return Ok(false);
    };
    tx.execute(
        "UPDATE articles SET lead_image_hash=?3
                WHERE id=?1 AND content_revision=?2 AND lead_image_hash IS NOT ?3",
        params![id, revision, sha],
    )
    .map(|n| n > 0)
    .map_err(|e| format!("Update ordered cover: {e}"))
}

fn link_article_media_tx(
    tx: &Connection,
    article_id: &str,
    media: &CachedMedia,
    now: i64,
) -> Result<(), String> {
    tx.execute(
        "INSERT OR IGNORE INTO media_assets (
            sha256, original_url, mime_type, byte_size, width, height,
            original_rel_path, preview_rel_path, created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            media.sha256,
            media.original_url,
            media.mime_type,
            media.byte_size,
            media.width as i64,
            media.height as i64,
            media.original_rel_path,
            media.preview_rel_path,
            now,
        ],
    )
    .map_err(|e| format!("Insert media_assets failed: {e}"))?;

    tx.execute(
        "INSERT INTO article_media (article_id, original_url, sha256)
         VALUES (?1, ?2, ?3) ON CONFLICT(article_id, original_url) DO NOTHING",
        params![article_id, media.original_url, media.sha256],
    )
    .map_err(|e| format!("Insert article_media failed: {e}"))?;

    Ok(())
}

fn insert_pending_media_rows_tx(
    tx: &Connection,
    article_id: &str,
    content_revision: i64,
    urls: &[String],
    referrer_url: Option<&str>,
    next_retry_at: i64,
    now_ms: i64,
) -> Result<(), String> {
    let mut seen = HashSet::new();
    for url in urls {
        if !seen.insert(url.as_str()) {
            continue;
        }
        tx.execute(
            "INSERT OR IGNORE INTO article_pending_media (
                article_id, content_revision, original_url, referrer_url,
                attempt_count, next_retry_at, created_at
            ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
            params![
                article_id,
                content_revision,
                url,
                referrer_url,
                next_retry_at,
                now_ms,
            ],
        )
        .map_err(|e| format!("Insert article_pending_media failed: {e}"))?;
    }
    Ok(())
}

const MEDIA_ACCESS_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM article_media m CROSS JOIN articles a ON a.id=m.article_id
    WHERE m.sha256=?1 AND a.is_stress=0 AND a.trashed_at IS NULL
) OR EXISTS (SELECT 1 FROM articles WHERE likelihood(lead_image_hash=?1,0.000001) AND is_stress=0 AND trashed_at IS NULL)";

const DISPLAY_PREFIX: usize = 8192;

fn prefix_text(bytes: &[u8]) -> Result<&str, String> {
    let head = &bytes[..bytes.len().min(DISPLAY_PREFIX)];
    match std::str::from_utf8(head) {
        Ok(s) => Ok(s),
        Err(e) if e.error_len().is_none() => {
            std::str::from_utf8(&head[..e.valid_up_to()]).map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

// SQLite supports incremental reads on TEXT as well as BLOB. Keep the handle
// within the page's read transaction and never materialize the full column.
fn read_prefix(conn: &Connection, rowid: i64) -> Result<String, String> {
    // A missing/non-text cell or invalidated blob affects only this projection.
    // Preserve connection, I/O, locking and corruption errors for the caller.
    let read = || -> rusqlite::Result<String> {
        let blob = conn.blob_open(
            rusqlite::DatabaseName::Main,
            "articles",
            "content_markdown",
            rowid,
            true,
        )?;
        let mut buf = vec![0; DISPLAY_PREFIX.min(blob.len())];
        if !buf.is_empty() {
            blob.read_at_exact(&mut buf, 0)?;
        }
        Ok(if blob.len() > DISPLAY_PREFIX {
            prefix_text(&buf).unwrap_or_default().to_owned()
        } else {
            String::from_utf8(buf).unwrap_or_default()
        })
    };
    match read() {
        Ok(text) => Ok(text),
        Err(rusqlite::Error::BlobSizeError) => Ok(String::new()),
        Err(rusqlite::Error::SqliteFailure(err, _))
            if err.code == rusqlite::ErrorCode::Unknown =>
        {
            // sqlite3_blob_open reports SQLITE_ERROR both for NULL cells and
            // broken schemas. Verify the column without loading the body.
            conn.query_row(
                "SELECT typeof(content_markdown) FROM articles WHERE rowid=?1",
                [rowid],
                |_| Ok(()),
            )
            .optional()
            .map_err(|e| format!("Check article display column: {e}"))?;
            Ok(String::new())
        }
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::OperationAborted | rusqlite::ErrorCode::TypeMismatch
            ) =>
        {
            Ok(String::new())
        }
        Err(err) => Err(format!("Read article display prefix: {err}")),
    }
}

fn visible_prefix(md: &str) -> String {
    // Discard an unfinished image (including its alt) or link destination at the cutoff.
    let mut head = md;
    if let Some((before, tail)) = head.rsplit_once("![") {
        if !tail.contains("](")
            || !tail
                .split_once("](")
                .is_some_and(|(_, url)| url.contains(')'))
        {
            head = before;
        }
    }
    if let Some((before, tail)) = head.rsplit_once("](") {
        if !tail.contains(')') {
            head = before;
        }
    }
    strip_markdown_to_visible_text(head)
}

fn clean_excerpt(md: &str) -> String {
    visible_prefix(md)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(220)
        .collect()
}

pub(crate) fn build_excerpt(markdown: &str, provided: Option<&str>) -> String {
    provided
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(260).collect())
        .unwrap_or_else(|| clean_excerpt(markdown))
}

fn untitled(title: &str) -> bool {
    matches!(title.trim(), "" | "无标题文章")
}

fn first_sentence(prefix: &str) -> String {
    let visible = visible_prefix(prefix);
    let first = visible
        .lines()
        .map(str::trim)
        .find(|l| !untitled(l))
        .unwrap_or("");
    let sentence = first
        .split_inclusive(['。', '！', '？', '.', '!', '?'])
        .next()
        .unwrap_or("");
    let title: String = sentence
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(48)
        .collect();
    if !title.is_empty() {
        title
    } else if prefix.contains("![") {
        "图片文章".into()
    } else {
        "无标题文章".into()
    }
}

fn project_summary(item: &mut ArticleSummary, prefix: &str) {
    item.display_title = if untitled(&item.title) {
        first_sentence(prefix)
    } else {
        item.title.clone()
    };
    if item.display_excerpt.is_empty() {
        item.display_excerpt = clean_excerpt(prefix);
    }
}

fn project_highlights(conn: &Connection, items: &mut [HighlightItem]) -> Result<(), String> {
    let mut titles = HashMap::<i64, String>::new();
    for h in items {
        let title = h.article_title.as_deref().unwrap_or_default();
        h.article_display_title = if untitled(title) {
            match titles.entry(h.article_rowid) {
                std::collections::hash_map::Entry::Vacant(e) => e
                    .insert(first_sentence(&read_prefix(conn, h.article_rowid)?))
                    .clone(),
                std::collections::hash_map::Entry::Occupied(e) => e.get().clone(),
            }
        } else {
            title.to_owned()
        };
    }
    Ok(())
}

/// Strict O(n) linear-time Markdown-to-visible-text stripper using stack matching and a
/// difference array (each byte visited O(1) times; zero quadratic backtracking even on
/// 100,000+ unpaired `[` or `(` characters).
///
/// Strips:
/// - Markdown images `![alt](...)` (including `<url>` and balanced parens)
/// - Markdown link destinations `[label](...)` -> keeps `label`
/// - Autolinks `<http(s)://...>` and bare `http(s)://...` URLs
/// - Markdown formatting punctuation
pub(crate) fn strip_markdown_to_visible_text(markdown: &str) -> String {
    let bytes = markdown.as_bytes();
    let len = bytes.len();

    // Pass 1 (O(n)): Match `(...)` destinations on each line (including `(<...>)` angle destinations).
    // Every byte is visited at most once.
    let mut paren_match: HashMap<usize, usize> = HashMap::new();
    let mut paren_stack: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'\\' if i + 1 < len => {
                i += 2;
                continue;
            }
            b'\n' => {
                paren_stack.clear();
            }
            b'(' => {
                // Fast-path angle-bracket destination `(<...>)` (single forward scan, never backtracks)
                let mut p = i + 1;
                while p < len && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                if p < len && bytes[p] == b'<' {
                    let mut q = p + 1;
                    while q < len && bytes[q] != b'>' && bytes[q] != b'\n' {
                        q += 1;
                    }
                    if q < len && bytes[q] == b'>' {
                        q += 1;
                        while q < len && bytes[q] != b')' && bytes[q] != b'\n' {
                            q += 1;
                        }
                        if q < len && bytes[q] == b')' {
                            paren_match.insert(i, q);
                            i = q + 1;
                            continue;
                        }
                    }
                    // Unclosed angle destination on this line: advance to `q` (O(1) amortized)
                    paren_stack.clear();
                    i = q;
                    continue;
                }
                paren_stack.push(i);
            }
            b')' => {
                if let Some(open_p) = paren_stack.pop() {
                    paren_match.insert(open_p, i);
                }
            }
            _ => {}
        }
        i += 1;
    }

    // Pass 2 (O(n)): Match `[` / `]` brackets across single paragraphs (cleared on blank lines)
    // and mark stripped ranges in an O(1)-per-interval difference array.
    let mut diff = vec![0_i32; len + 1];
    let mut bracket_stack: Vec<(usize, bool)> = Vec::new();
    let mut j = 0usize;
    while j < len {
        match bytes[j] {
            b'\\' if j + 1 < len => {
                j += 2;
                continue;
            }
            b'\n' if j + 1 < len && bytes[j + 1] == b'\n' => {
                bracket_stack.clear();
            }
            b'[' => {
                let is_image = j > 0 && bytes[j - 1] == b'!';
                bracket_stack.push((j, is_image));
            }
            b']' => {
                if let Some((open_b, is_image)) = bracket_stack.pop() {
                    if let Some(&close_p) = paren_match.get(&(j + 1)) {
                        if is_image {
                            // Strip entire `![alt](dest)`
                            diff[open_b - 1] += 1;
                            diff[close_p + 1] -= 1;
                        } else {
                            // Strip `[` and `](dest)`, preserving inner visible link label
                            diff[open_b] += 1;
                            diff[open_b + 1] -= 1;
                            diff[j] += 1;
                            diff[close_p + 1] -= 1;
                        }
                    }
                }
            }
            _ => {}
        }
        j += 1;
    }

    // Pass 3 (O(n)): Apply difference-array mask preserving valid UTF-8 characters.
    let mut stage1 = String::with_capacity(len);
    let mut active_strip = 0_i32;
    let mut k = 0usize;
    let mut last_was_stripped = false;
    while k < len {
        let ch = markdown[k..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        let mut stripped_here = false;
        for &delta in &diff[k..k + ch_len] {
            active_strip += delta;
            if active_strip > 0 {
                stripped_here = true;
            }
        }
        if stripped_here {
            if !last_was_stripped {
                stage1.push(' ');
                last_was_stripped = true;
            }
        } else {
            stage1.push(ch);
            last_was_stripped = false;
        }
        k += ch_len;
    }

    // Pass 4 (O(n)): Strip autolinks `<http(s)://...>` and bare `http(s)://...` URLs + Markdown punctuation
    let mut out = String::with_capacity(stage1.len());
    let mut rest = stage1.as_str();
    while !rest.is_empty() {
        if rest.starts_with("<http://") || rest.starts_with("<https://") {
            if let Some(end) = rest.find(|c: char| c == '>' || c.is_whitespace()) {
                let skip = if rest.as_bytes()[end] == b'>' {
                    end + 1
                } else {
                    end
                };
                out.push(' ');
                rest = &rest[skip..];
                continue;
            } else {
                break;
            }
        }
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '>' | ')' | ']' | '"' | '\'')
                })
                .unwrap_or(rest.len());
            out.push(' ');
            rest = &rest[end..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        if matches!(
            ch,
            '#' | '*' | '_' | '`' | '~' | '>' | '-' | '|' | '[' | ']' | '(' | ')' | '<'
        ) {
            out.push(' ');
        } else {
            out.push(ch);
        }
        rest = &rest[ch.len_utf8()..];
    }

    out
}

pub fn effective_content_chars(markdown: &str) -> usize {
    strip_markdown_to_visible_text(markdown)
        .chars()
        .filter(|c| !c.is_whitespace())
        .count()
}

/// Prevents downgrading a full RSS article to a shorter summary/paywall snippet,
/// pure-image payload, or link-stuffed boilerplate.
pub(crate) fn is_significantly_richer_content(old_md: &str, new_md: &str) -> bool {
    let old_visible = strip_markdown_to_visible_text(old_md);
    let new_visible = strip_markdown_to_visible_text(new_md);
    let old_chars = old_visible.chars().filter(|c| !c.is_whitespace()).count();
    let new_chars = new_visible.chars().filter(|c| !c.is_whitespace()).count();
    if new_chars == 0 || new_chars <= old_chars {
        return false;
    }

    let (old_words, _) = estimate_reading_stats(&old_visible);
    let (new_words, _) = estimate_reading_stats(&new_visible);
    if new_words < old_words {
        return false;
    }

    let words_richer = new_words > old_words.saturating_add(20)
        && new_words.saturating_mul(10) >= old_words.saturating_mul(12);
    let chars_richer = new_chars > old_chars.saturating_add(80)
        && new_chars.saturating_mul(10) >= old_chars.saturating_mul(12);
    words_richer || chars_richer
}

#[cfg(test)]
thread_local! {static GC_CALLS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};}
fn run_startup_media_gc(conn: &mut Connection, media_root: &Path) {
    let live_hashes_res: Result<HashSet<String>, String> = (|| {
        let tx = conn
            .transaction()
            .map_err(|e| format!("Begin startup media GC tx failed: {e}"))?;
        if tx
            .prepare("PRAGMA foreign_key_check")
            .and_then(|mut q| q.exists([]))
            .map_err(|e| e.to_string())?
        {
            return Err("GC: foreign key violation".into());
        }
        schema::verify_media(&tx, None)?;
        let _ = prune_orphan_media_rows(&tx)?;
        let mut stmt = tx
            .prepare("SELECT sha256 FROM media_assets")
            .map_err(|e| format!("Prepare live media query failed: {e}"))?;
        let hashes: HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("Query live media hashes failed: {e}"))?
            .collect::<Result<HashSet<_>, _>>()
            .map_err(|e| format!("Collect live media hashes failed: {e}"))?;
        drop(stmt);
        tx.commit()
            .map_err(|e| format!("Commit startup media GC tx failed: {e}"))?;
        Ok(hashes)
    })();

    match live_hashes_res {
        Ok(live_hashes) => {
            #[cfg(test)]
            GC_CALLS.set(GC_CALLS.get() + 1);
            let _ = gc_unreferenced_media_files(media_root, &live_hashes);
        }
        Err(err) => {
            // Plan v2.2 iron rule: if DB verification fails, NEVER delete disk files.
            eprintln!("[kuu] Skipping startup media disk GC due to DB query error: {err}");
        }
    }
}

fn rebuild_article_fts_pretokenized_conn(
    tx: &Connection,
    rowid: i64,
    article_id: &str,
    title_tokens: &str,
    excerpt_tokens: &str,
    content_tokens: &str,
    author_tokens: &str,
) -> Result<(), String> {
    tx.execute("DELETE FROM articles_fts WHERE rowid = ?1", params![rowid])
        .map_err(|e| format!("Delete old FTS row failed: {e}"))?;
    tx.execute(
        "INSERT INTO articles_fts (rowid, article_id, title_tokens, excerpt_tokens, content_tokens, author_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            rowid,
            article_id,
            title_tokens,
            excerpt_tokens,
            content_tokens,
            author_tokens,
        ],
    )
    .map_err(|e| format!("Insert FTS row failed: {e}"))?;
    Ok(())
}

fn rebuild_article_fts_conn(
    tx: &Connection,
    rowid: i64,
    article_id: &str,
    title: &str,
    excerpt: &str,
    content_tokens: &str,
    author: &str,
) -> Result<(), String> {
    rebuild_article_fts_pretokenized_conn(
        tx,
        rowid,
        article_id,
        &tokenize_to_index_string(title),
        &tokenize_to_index_string(excerpt),
        content_tokens,
        &tokenize_to_index_string(author),
    )
}

fn prune_orphan_media_rows(tx: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = tx
        .prepare(
            "SELECT m.sha256 FROM media_assets m
             WHERE NOT EXISTS (SELECT 1 FROM article_media am WHERE am.sha256 = m.sha256)
               AND NOT EXISTS (SELECT 1 FROM articles a WHERE a.lead_image_hash = m.sha256) AND NOT EXISTS (SELECT 1 FROM article_media_holds h WHERE h.sha256=m.sha256)",
        )
        .map_err(|e| format!("Query orphan media failed: {e}"))?;
    let hashes: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .map_err(|e| format!("Map orphan media failed: {e}"))?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    drop(stmt);

    for sha in &hashes {
        tx.execute("DELETE FROM media_assets WHERE sha256 = ?1", params![sha])
            .map_err(|e| format!("Delete orphan media row failed: {e}"))?;
    }
    Ok(hashes)
}

/// Strictly deletes ONLY rows marked with internal `is_stress = 1` — NEVER touches user articles or tags.
#[cfg(any(test, debug_assertions))]
fn cleanup_stress_rows_conn(conn: &mut Connection) -> Result<(usize, Vec<String>), String> {
    let tx = conn.transaction().map_err(|e| format!("Cleanup tx failed: {e}"))?;
    tx.execute(
        "DELETE FROM highlights_fts WHERE rowid IN (
            SELECT h.rowid FROM highlights h
            JOIN articles a ON a.id = h.article_id
            WHERE a.is_stress = 1
        )",
        [],
    )
    .map_err(|e| format!("Cleanup highlights_fts failed: {e}"))?;
    tx.execute(
        "DELETE FROM articles_fts WHERE rowid IN (SELECT rowid FROM articles WHERE is_stress = 1)",
        [],
    )
    .map_err(|e| format!("Cleanup articles_fts failed: {e}"))?;
    let removed = tx
        .execute("DELETE FROM articles WHERE is_stress = 1", [])
        .map_err(|e| format!("Cleanup articles failed: {e}"))?;
    let orphans = prune_orphan_media_rows(&tx)?;
    tx.commit().map_err(|e| format!("Commit cleanup failed: {e}"))?;
    Ok((removed, orphans))
}

fn configure_writer_connection(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16000;",
    )
    .map_err(|e| format!("Failed configuring SQLite writer PRAGMAs: {e}"))
}

fn open_readonly_connection(db_path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed opening readonly SQLite connection: {e}"))?;
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -8000;",
    )
    .map_err(|e| format!("Failed configuring readonly PRAGMAs: {e}"))?;
    Ok(conn)
}

fn ensure_column(conn: &Connection, table: &str, col: &str, alter_sql: &str) -> Result<(), String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| format!("PRAGMA table_info({table}) failed: {e}"))?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| format!("Query table_info failed: {e}"))?
        .filter_map(Result::ok)
        .collect();
    if !cols.iter().any(|c| c == col) {
        conn.execute(alter_sql, [])
            .map_err(|e| format!("Alter {table}.{col} failed: {e}"))?;
    }
    Ok(())
}

pub(crate) mod backup;
pub(crate) mod export;
pub(crate) mod lifecycle;
mod media_refs;
mod schema;
use lifecycle::active;
const CURRENT_SCHEMA_VERSION: i64 = 4;

fn run_migrations(conn: &mut Connection) -> Result<(), String> {
    // 0. Check schema version FIRST — strictly refuse opening/downgrading future-version databases!
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|e| format!("Read user_version failed: {e}"))?;

    if user_version > CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "Database schema version {user_version} is newer than supported version {CURRENT_SCHEMA_VERSION}; refusing to open"
        ));
    }

    if user_version == 4 {
        return Ok(());
    }
    if schema::is_new(conn)? {
        if user_version != 0 {
            return Err("Empty database with nonzero schema version".into());
        }
        return schema::initialize(conn, true);
    }
    // 1. Create base tables (no indexes on migrated columns yet so legacy v1 DBs never fail!)
    conn.execute_batch(schema::LEGACY)
        .map_err(|e| format!("Base table creation failed: {e}"))?;

    // 2. Strictly isolated v1 -> v2 migration block: existing v2 DBs NEVER re-run legacy
    //    highlight backfills, user_edited heuristics, or full FTS rebuilds!
    if user_version < 2 {
        ensure_column(
            conn,
            "articles",
            "user_edited",
            "ALTER TABLE articles ADD COLUMN user_edited INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            conn,
            "articles",
            "is_stress",
            "ALTER TABLE articles ADD COLUMN is_stress INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            conn,
            "highlights",
            "end_paragraph_index",
            "ALTER TABLE highlights ADD COLUMN end_paragraph_index INTEGER NOT NULL DEFAULT 0",
        )?;

        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_articles_status_clipped_id ON articles(status, clipped_at DESC, id DESC);
             CREATE INDEX IF NOT EXISTS idx_articles_clipped_id ON articles(clipped_at DESC, id DESC);
             CREATE INDEX IF NOT EXISTS idx_articles_starred_clipped_id ON articles(is_starred, clipped_at DESC, id DESC);
             CREATE INDEX IF NOT EXISTS idx_articles_is_stress ON articles(is_stress);
             CREATE INDEX IF NOT EXISTS idx_highlights_article ON highlights(article_id, paragraph_index, start_offset);
             CREATE INDEX IF NOT EXISTS idx_highlights_created ON highlights(created_at DESC, id DESC);",
        )
        .map_err(|e| format!("v2 index creation failed: {e}"))?;

        let tx = conn
            .transaction()
            .map_err(|e| format!("Begin v2 migration tx failed: {e}"))?;

        // Backfill end_paragraph_index for legacy highlights
        tx.execute(
            "UPDATE highlights SET end_paragraph_index = paragraph_index WHERE end_paragraph_index < paragraph_index",
            [],
        )
        .map_err(|e| format!("Backfill end_paragraph_index failed: {e}"))?;

        // Only mark rows matching ALL legacy synthetic stress signatures (never touch real user articles by URL alone)
        tx.execute(
            "UPDATE articles SET is_stress = 1
             WHERE canonical_url LIKE 'https://stress.kuu.local/%'
               AND site_name = 'stress.kuu.local'
               AND tags_json LIKE '%\"__kuu_stress__\"%'
               AND author IN ('Kuu Bench', 'Stress Feed', 'RSS Worker')",
            [],
        )
        .map_err(|e| format!("Migrate legacy stress rows failed: {e}"))?;

        // Conservatively protect legacy user-modified articles from duplicate-clip overwrite
        tx.execute(
            "UPDATE articles SET user_edited = 1 WHERE is_stress = 0 AND updated_at > clipped_at",
            [],
        )
        .map_err(|e| format!("Protect legacy edited articles failed: {e}"))?;

        // Rebuild BOTH FTS tables in bounded rowid batches (LIMIT 200) to avoid OOM on large legacy databases
        tx.execute("DELETE FROM articles_fts", [])
            .map_err(|e| format!("Clear articles_fts for v2 rebuild failed: {e}"))?;
        let mut last_article_rowid: i64 = 0;
        loop {
            let batch: Vec<(i64, String, String, String, String, String)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT rowid, id, title, excerpt, content_markdown, COALESCE(author, '')
                         FROM articles
                         WHERE rowid > ?1
                         ORDER BY rowid ASC
                         LIMIT 200",
                    )
                    .map_err(|e| format!("Prepare v2 articles FTS batch failed: {e}"))?;
                let mapped = stmt
                    .query_map(params![last_article_rowid], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    })
                    .map_err(|e| format!("Query v2 articles batch failed: {e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("Collect v2 articles batch failed: {e}"))?
            };
            if batch.is_empty() {
                break;
            }
            for (rowid, id, title, excerpt, md, author) in batch {
                last_article_rowid = rowid;
                let content_tokens = tokenize_to_index_string(&md);
                rebuild_article_fts_conn(&tx, rowid, &id, &title, &excerpt, &content_tokens, &author)?;
            }
        }

        tx.execute("DELETE FROM highlights_fts", [])
            .map_err(|e| format!("Clear highlights_fts for v2 rebuild failed: {e}"))?;
        let mut last_hl_rowid: i64 = 0;
        loop {
            let batch: Vec<(i64, String, String, String, String)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT rowid, id, article_id, quote, note
                         FROM highlights
                         WHERE rowid > ?1
                         ORDER BY rowid ASC
                         LIMIT 200",
                    )
                    .map_err(|e| format!("Prepare v2 highlights FTS batch failed: {e}"))?;
                let mapped = stmt
                    .query_map(params![last_hl_rowid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .map_err(|e| format!("Query v2 highlights batch failed: {e}"))?;
                mapped
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("Collect v2 highlights batch failed: {e}"))?
            };
            if batch.is_empty() {
                break;
            }
            for (rowid, hid, aid, quote, note) in batch {
                last_hl_rowid = rowid;
                tx.execute(
                    "INSERT INTO highlights_fts (rowid, highlight_id, article_id, quote_tokens, note_tokens)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        rowid,
                        hid,
                        aid,
                        tokenize_to_index_string(&quote),
                        tokenize_to_index_string(&note),
                    ],
                )
                .map_err(|e| format!("Rebuild highlights_fts failed: {e}"))?;
            }
        }

        tx.pragma_update(None, "user_version", 2_i64)
            .map_err(|e| format!("Update user_version to 2 failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("Commit v2 migration failed: {e}"))?;
    }

    // 3. Independent atomic v2 -> v3 migration transaction: feeds, feed_entries, content_revision & FK check
    if user_version < 3 {
        let tx = conn
            .transaction()
            .map_err(|e| format!("Begin v3 migration tx failed: {e}"))?;

        tx.execute_batch(schema::RSS)
            .map_err(|e| format!("Create v3 RSS tables failed: {e}"))?;

        ensure_column(
            &tx,
            "articles",
            "content_revision",
            "ALTER TABLE articles ADD COLUMN content_revision INTEGER NOT NULL DEFAULT 1",
        )?;

        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_articles_source_type ON articles(source_type, clipped_at DESC, id DESC);
             CREATE INDEX IF NOT EXISTS idx_feeds_enabled_fetched ON feeds(enabled, last_fetched_at);",
        )
        .map_err(|e| format!("Create v3 indexes failed: {e}"))?;

        // Verify foreign key integrity before committing v3
        let fk_violation: Option<String> = tx
            .query_row("PRAGMA foreign_key_check", [], |row| {
                let table: String = row.get(0)?;
                let rowid: Option<i64> = row.get(1)?;
                let parent: String = row.get(2)?;
                Ok(format!("table={table} rowid={rowid:?} parent={parent}"))
            })
            .optional()
            .map_err(|e| format!("PRAGMA foreign_key_check failed: {e}"))?;
        if let Some(violation) = fk_violation {
            return Err(format!(
                "Foreign key integrity check failed during v3 migration: {violation}"
            ));
        }

        tx.pragma_update(None, "user_version", 3_i64)
            .map_err(|e| format!("Update user_version to 3 failed: {e}"))?;
        tx.commit()
            .map_err(|e| format!("Commit v3 migration failed: {e}"))?;
        schema::checkpoint("v3");
    }

    // Smooth additive upgrades for already-v3 databases created prior to etag_source_url / article_pending_media
    ensure_column(
        conn,
        "feeds",
        "etag_source_url",
        "ALTER TABLE feeds ADD COLUMN etag_source_url TEXT",
    )?;
    conn.execute_batch(schema::COMPAT)
        .map_err(|e| e.to_string())?;
    schema::upgrade(conn)
}

fn seed_welcome(tx: &Connection) -> Result<(), String> {
    let now = Utc::now().timestamp_millis();
    let id = Uuid::new_v4().to_string();
    let title = "欢迎来到 Kuu · 本地优先的静心阅读空间";
    let excerpt = "将信息流留在门外，把值得细读的文字与思考留在这里。";
    let md = r#"# 欢迎来到 Kuu · 本地优先的静心阅读空间

> **空（Kuu）**——无限少，亦无限多。把外界喧嚣的信息流挡在门外，只为真正值得停留的文字留出一张温润的书桌。

## 这张书桌如何工作

1. **剪存**　在浏览器里用 Kuu 保存文章，稍后在暂存箱里阅读。
2. **阅读**　点击大纲跳转到章节，也可以换一种纸色或字体。
3. **批注**　选中文字即可高亮、写批注。在「高亮与批注」里重温这些段落。

## 阅读与思考

读到喜欢的句子时，不妨写下它让你想起的人和事。
"#;

    let (wc, rt) = estimate_reading_stats(md);

    tx.execute(
        "INSERT INTO articles (
            id, canonical_url, original_url, title, author, site_name, published_at,
            clipped_at, updated_at, status, source_type, excerpt, content_markdown,
            content_html, word_count, reading_time_min, tags_json, is_starred,
            scroll_progress, user_edited, is_stress,media_pinned_at,clip_frozen_at
        ) VALUES (?1, 'https://kuu.local/welcome', 'https://kuu.local/welcome', ?2, 'Kuu', 'kuu.local', '2026-12-27',
                  ?3, ?3, 'inbox', 'manual', ?4, ?5, '', ?6, ?7, '[\"指南\",\"禅意\"]', 1, 0.0, 0, 0,?3,?3)",
        params![id, title, now, excerpt, md, wc, rt],
    )
    .map_err(|e| format!("Seed article failed: {e}"))?;
    let a_rowid = tx.last_insert_rowid();
    schema::checkpoint("seed");

    let md_tokens = tokenize_to_index_string(md);
    rebuild_article_fts_conn(tx, a_rowid, &id, title, excerpt, &md_tokens, "Kuu")?;

    let hid = Uuid::new_v4().to_string();
    // markdown-it renders `<blockquote>\n<p>...</p>\n</blockquote>`, so TreeWalker sees a leading "\n" text node
    let blockquote_dom_text = "\n空（Kuu）——无限少，亦无限多。把外界喧嚣的信息流挡在门外，只为真正值得停留的文字留出一张温润的书桌。";
    let quote = "把外界喧嚣的信息流挡在门外，只为真正值得停留的文字留出一张温润的书桌。";
    let quote_byte_pos = blockquote_dom_text.find(quote).unwrap_or(0);
    let quote_start_off = blockquote_dom_text[..quote_byte_pos].encode_utf16().count() as i64;
    let quote_end_off = quote_start_off + quote.encode_utf16().count() as i64;
    let note = "先收藏，再慢慢读。";
    tx.execute(
        "INSERT INTO highlights (
            id, article_id, color, quote, prefix, suffix,
            paragraph_index, end_paragraph_index, start_offset, end_offset,
            note, tags_json, created_at, updated_at
        ) VALUES (?1, ?2, 'amber', ?3, '', '', 1, 1, ?4, ?5, ?6, '[\"哲学\"]', ?7, ?7)",
        params![hid, id, quote, quote_start_off, quote_end_off, note, now],
    )
    .map_err(|e| format!("Seed highlight failed: {e}"))?;
    let h_rowid = tx.last_insert_rowid();

    tx.execute(
        "INSERT INTO highlights_fts (rowid, highlight_id, article_id, quote_tokens, note_tokens)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            h_rowid,
            hid,
            id,
            tokenize_to_index_string(quote),
            tokenize_to_index_string(note),
        ],
    )
    .map_err(|e| format!("Seed highlight FTS failed: {e}"))?;

    Ok(())
}

fn map_article_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArticleSummary> {
    let tags_raw: String = row.get(14)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    let is_starred_int: i64 = row.get(16)?;
    let excerpt: String = row.get(11)?;
    Ok(ArticleSummary {
        display_title: String::new(),
        display_excerpt: clean_excerpt(&excerpt),
        content_revision: row.get(19)?,
        rowid: row.get(20)?,
        trash_generation: row.get(21)?,
        clip_frozen_at: row.get(22)?,
        media_pinned_at: row.get(23)?,
        id: row.get(0)?,
        canonical_url: row.get(1)?,
        original_url: row.get(2)?,
        title: row.get(3)?,
        author: row.get(4)?,
        site_name: row.get(5)?,
        published_at: row.get(6)?,
        clipped_at: row.get(7)?,
        updated_at: row.get(8)?,
        status: row.get(9)?,
        source_type: row.get(10)?,
        excerpt,
        word_count: row.get(12)?,
        reading_time_min: row.get(13)?,
        tags,
        lead_image_hash: row.get(15)?,
        is_starred: is_starred_int != 0,
        scroll_progress: row.get(17)?,
        highlight_count: row.get(18)?,
    })
}

fn map_highlight_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HighlightItem> {
    let tags_raw: String = row.get(13)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    let p_start: i64 = row.get(8)?;
    let p_end_raw: i64 = row.get(9)?;
    let p_end = if p_end_raw < p_start { p_start } else { p_end_raw };
    Ok(HighlightItem {
        article_display_title: String::new(),
        article_rowid: row.get(16)?,
        trash_generation: row.get(17)?,
        id: row.get(0)?,
        article_id: row.get(1)?,
        article_title: row.get(2)?,
        article_url: row.get(3)?,
        color: row.get(4)?,
        quote: row.get(5)?,
        prefix: row.get(6)?,
        suffix: row.get(7)?,
        paragraph_index: p_start,
        end_paragraph_index: p_end,
        start_offset: row.get(10)?,
        end_offset: row.get(11)?,
        note: row.get(12)?,
        tags,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

fn map_feed_record_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FeedRecord> {
    let fetch_full_text_int: i64 = row.get(8)?;
    let enabled_int: i64 = row.get(9)?;
    Ok(FeedRecord {
        item: FeedItem {
            id: row.get(0)?,
            url: row.get(1)?,
            site_url: row.get(3)?,
            title: row.get(4)?,
            description: row.get(5)?,
            folder: row.get(6)?,
            fetch_interval_min: row.get(7)?,
            fetch_full_text: fetch_full_text_int != 0,
            enabled: enabled_int != 0,
            last_fetched_at: row.get(12)?,
            last_success_at: row.get(13)?,
            last_error: row.get(14)?,
            consecutive_errors: row.get(15)?,
            article_count: row.get(16)?,
            created_at: row.get(17)?,
            updated_at: row.get(18)?,
        },
        canonical_feed_url: row.get(2)?,
        etag: row.get(10)?,
        last_modified: row.get(11)?,
        etag_source_url: row.get(19)?,
    })
}

fn load_feed_record_conn(conn: &Connection, id: &str) -> Result<Option<FeedRecord>, String> {
    conn.query_row(
        "SELECT f.id, f.url, f.canonical_feed_url, f.site_url, f.title, f.description,
                f.folder, f.fetch_interval_min, f.fetch_full_text, f.enabled,
                f.etag, f.last_modified, f.last_fetched_at, f.last_success_at,
                f.last_error, f.consecutive_errors,
                (SELECT COUNT(DISTINCT fe.article_id)
                 FROM feed_entries fe
                 JOIN articles a ON a.id = fe.article_id
                 WHERE fe.feed_id = f.id AND a.is_stress = 0 AND a.trashed_at IS NULL) AS article_count,
                f.created_at, f.updated_at, f.etag_source_url
         FROM feeds f
         WHERE f.id = ?1",
        params![id],
        map_feed_record_row,
    )
    .optional()
    .map_err(|e| format!("Load feed record failed: {e}"))
}

fn load_article_media_map_conn(
    conn: &Connection,
    article_id: &str,
) -> Result<HashMap<String, MediaAssetRef>, String> {
    let mut media_map = HashMap::new();
    let mut stmt = conn
        .prepare(
            "SELECT am.original_url, m.sha256, m.mime_type, m.width, m.height, m.picgo_url
             FROM article_media am
             JOIN media_assets m ON m.sha256 = am.sha256
             WHERE am.article_id = ?1",
        )
        .map_err(|e| format!("Prepare media map failed: {e}"))?;

    let rows = stmt
        .query_map(params![article_id], |row| {
            let original_url: String = row.get(0)?;
            let sha256: String = row.get(1)?;
            Ok(MediaAssetRef {
                preview_url: format!("kuu-media://localhost/preview/{sha256}"),
                original_local_url: format!("kuu-media://localhost/original/{sha256}"),
                sha256,
                original_url,
                mime_type: row.get(2)?,
                width: row.get::<_, i64>(3)?.max(0) as u32,
                height: row.get::<_, i64>(4)?.max(0) as u32,
                picgo_url: row.get(5)?,
            })
        })
        .map_err(|e| format!("Query media map failed: {e}"))?;

    for r in rows {
        let item = r.map_err(|e| format!("Map media ref failed: {e}"))?;
        media_map.insert(item.original_url.clone(), item);
    }

    Ok(media_map)
}

fn load_article_detail_conn(conn: &Connection, id: &str) -> Result<Option<ArticleDetail>, String> {
    let row_opt = conn
        .query_row(
            "SELECT a.id, a.canonical_url, a.original_url, a.title, a.author, a.site_name,
                    a.published_at, a.clipped_at, a.updated_at, a.status, a.source_type,
                    a.excerpt, a.word_count, a.reading_time_min, a.tags_json,
                    a.lead_image_hash, a.is_starred, a.scroll_progress,
                    (SELECT COUNT(*) FROM highlights h WHERE h.article_id = a.id) AS h_cnt,
                    a.content_revision, a.rowid,a.trash_generation,a.clip_frozen_at,a.media_pinned_at, a.content_markdown, a.content_html,
                    a.obsidian_article_path, a.obsidian_notes_path, a.obsidian_synced_at
             FROM articles a
             WHERE a.id = ?1 AND a.is_stress=0 AND a.trashed_at IS NULL",
            params![id],
            |row| {
                let summary = map_article_summary_row(row)?;
                Ok((
                    summary,
                    row.get::<_, String>(24)?,
                    row.get::<_, String>(25)?,
                    row.get::<_, Option<String>>(26)?,
                    row.get::<_, Option<String>>(27)?,
                    row.get::<_, Option<i64>>(28)?,
                ))
            },
        )
        .optional()
        .map_err(|e| format!("Load article detail failed: {e}"))?;

    let Some((
        mut summary,
        content_markdown,
        content_html,
        ob_art,
        ob_notes,
        ob_ts,
    )) = row_opt
    else {
        return Ok(None);
    };

    project_summary(&mut summary, prefix_text(content_markdown.as_bytes())?);
    let media_map = load_article_media_map_conn(conn, id)?;

    Ok(Some(ArticleDetail {
        summary,
        content_markdown,
        content_html,
        media_map,
        obsidian_article_path: ob_art,
        obsidian_notes_path: ob_notes,
        obsidian_synced_at: ob_ts,
    }))
}

fn load_highlight_conn(conn: &Connection, id: &str) -> Result<Option<HighlightItem>, String> {
    conn.query_row(
        "SELECT h.id, h.article_id, a.title, a.original_url, h.color, h.quote,
                h.prefix, h.suffix, h.paragraph_index, h.end_paragraph_index,
                h.start_offset, h.end_offset, h.note, h.tags_json,
                h.created_at, h.updated_at, a.rowid,a.trash_generation
         FROM highlights h
         JOIN articles a ON a.id = h.article_id AND a.is_stress=0 AND a.trashed_at IS NULL
         WHERE h.id = ?1",
        params![id],
        map_highlight_row,
    )
    .optional()
    .map_err(|e| format!("Load highlight failed: {e}"))
}

// A display-only read must never roll back or report failure for a committed
// annotation. Recheck identity in case another instance reused the rowid.
fn project_saved_highlight(conn: &Connection, item: &mut HighlightItem) {
    let title = item.article_title.as_deref().unwrap_or_default();
    if !untitled(title) {
        item.article_display_title = title.to_owned();
        return;
    }
    item.article_display_title = "无标题文章".into();
    let result = (|| -> Result<(), String> {
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.query_row(
            "SELECT 1 FROM articles WHERE rowid=?1 AND id=?2 AND is_stress=0 AND trashed_at IS NULL",
            params![item.article_rowid, item.article_id],
            |_| Ok(()),
        )
        .map_err(|e| e.to_string())?;
        project_highlights(&tx, std::slice::from_mut(item))
    })();
    if let Err(e) = result {
        eprintln!("[kuu] Saved highlight title unavailable: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn subscription(db: &Database) -> RssIngestArticle {
        let feed = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://example.com/rss".into(),
                canonical_feed_url: "https://example.com/rss".into(),
                site_url: None,
                title: "Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: true,
            })
            .await
            .unwrap()
            .0;
        RssIngestArticle {
            feed_id: feed.id,
            guid: "g".into(),
            canonical_url: "https://example.com/post".into(),
            original_url: "https://example.com/post".into(),
            title: "标题".into(),
            author: None,
            site_name: None,
            published_at: None,
            excerpt: "摘要".into(),
            content_markdown: "摘要".into(),
            content_html: String::new(),
            clipped_at: 1,
            pending_image_urls: vec![],
            referrer_url: None,
            initial_pending_retry_at: 0,
        }
    }
    async fn insert_subscription(db: &Database, item: RssIngestArticle) -> String {
        let RssUpsertOutcome::Inserted { article_id, .. } =
            db.upsert_rss_item(item, false).await.unwrap()
        else {
            panic!()
        };
        article_id
    }

    #[tokio::test]
    async fn rss_double_insert_and_confirmation_recheck() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            Database::open(dir.path()).unwrap(),
            Database::open(dir.path()).unwrap(),
        );
        let item = subscription(&a).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let insert = |db: Database| {
            let gate = barrier.clone();
            let item = item.clone();
            tokio::spawn(async move {
                gate.wait().await;
                db.upsert_rss_item(item, false).await.unwrap()
            })
        };
        let (x, y) = tokio::join!(insert(a.clone()), insert(b.clone()));
        match (x.unwrap(), y.unwrap()) {
            (
                RssUpsertOutcome::Duplicate { article_id: a },
                RssUpsertOutcome::Inserted { article_id: b, .. },
            )
            | (
                RssUpsertOutcome::Inserted { article_id: b, .. },
                RssUpsertOutcome::Duplicate { article_id: a },
            ) => assert_eq!(a, b),
            pair => panic!("{pair:?}"),
        }
        let c = Connection::open(&a.inner.db_path).unwrap();
        let id: String = c
            .query_row("SELECT id FROM articles WHERE source_type='rss'", [], |r| {
                r.get(0)
            })
            .unwrap();
        c.execute("WITH RECURSIVE n(i) AS(SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2001)
        INSERT INTO highlights(id,article_id,quote,note,created_at,updated_at) SELECT 'note'||i,?,'q',CASE WHEN i=1 THEN ' 批注 ' ELSE '  ' END,i,i FROM n",[&id]).unwrap();
        c.execute("INSERT INTO highlights_fts(rowid,highlight_id,article_id) SELECT rowid,id,article_id FROM highlights WHERE article_id=?", [&id]).unwrap();
        let preview = a.delete_preview(id.clone(), 0).await.unwrap();
        assert_eq!((preview.highlights, preview.notes), (2001, 1));
        b.update_highlight(
            0,
            UpdateHighlightInput {
                id: "note1".into(),
                color: None,
                note: Some("更改".into()),
                tags: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(a.delete_article(preview).await.unwrap_err(), "TrashChanged");
        let old = a
            .delete_article(a.delete_preview(id, 0).await.unwrap())
            .await
            .unwrap();
        assert_eq!(a.purge(vec![old], false).await.unwrap(), 1);
        schema::verify(&c).unwrap();
    }
    #[tokio::test]
    async fn lifecycle_dual_keys_restore_and_return() {
        use RssUpsertOutcome::*;
        let t = tempfile::tempdir().unwrap();
        let db = Database::open(t.path()).unwrap();
        let other = Database::open(t.path()).unwrap();
        let item = subscription(&db).await;
        let x = insert_subscription(&db, item.clone()).await;
        let p = db.delete_preview(x.clone(), 0).await.unwrap();
        assert!(p.subscribed);
        let old = db.delete_article(p.clone()).await.unwrap();
        assert_eq!(other.delete_article(p).await.unwrap(), old);
        assert!(db.get_article(x.clone()).await.unwrap().is_none());
        assert_eq!(
            db.get_rss_stats().await.unwrap().total_subscribed_articles,
            0
        );
        let mut changed = item.clone();
        changed.guid = "new".into();
        let mut moved = item.clone();
        moved.canonical_url = "https://example.com/new".into();
        for entry in [item.clone(), changed.clone(), moved] {
            assert_eq!(
                db.upsert_rss_item(entry, false).await.unwrap(),
                SkippedTrashed
            )
        }
        let y = db
            .upsert_clip(ClipOrigin::Browser, clip(&item.original_url))
            .await
            .unwrap()
            .article
            .summary;
        assert_ne!(x, y.id);
        assert!(y.clip_frozen_at.is_some());
        assert_eq!(
            db.restore(x.clone(), 1).await.unwrap_err(),
            "RestoreConflict"
        );
        assert_eq!(
            db.upsert_rss_item(item.clone(), false).await.unwrap(),
            SkippedConflict
        );
        assert_eq!(
            db.upsert_rss_item(changed, false).await.unwrap(),
            LinkedExisting {
                article_id: y.id.clone()
            }
        );
        assert_eq!(
            other.trash_page(None, None).await.unwrap(),
            vec![old.clone()]
        );
        assert_eq!(db.purge(vec![old], false).await.unwrap(), 1);
        assert_eq!(
            db.upsert_rss_item(item.clone(), false).await.unwrap(),
            Duplicate {
                article_id: y.id.clone()
            }
        );
        let y = db
            .delete_article(db.delete_preview(y.id, 0).await.unwrap())
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            db.purge(vec![y.clone()], false),
            other.purge(vec![y], false)
        );
        assert_eq!(a.unwrap() + b.unwrap(), 1);
        let z = insert_subscription(&db, item.clone()).await;
        assert_ne!(z, x);
        assert_eq!(
            db.upsert_rss_item(item, false).await.unwrap(),
            Duplicate { article_id: z }
        );
    }
    #[tokio::test]
    async fn same_url_concurrent_restore_and_old_batch_do_not_erase_the_winner() {
        let t = tempfile::tempdir().unwrap();
        let a = Database::open(t.path()).unwrap();
        let b = Database::open(t.path()).unwrap();
        let item = subscription(&a).await;
        let x = insert_subscription(&a, item.clone()).await;
        let first = a
            .delete_article(a.delete_preview(x.clone(), 0).await.unwrap())
            .await
            .unwrap();
        let y = b
            .upsert_clip(ClipOrigin::Browser, clip(&item.original_url))
            .await
            .unwrap()
            .article
            .summary
            .id;
        let second = b
            .delete_article(b.delete_preview(y.clone(), 0).await.unwrap())
            .await
            .unwrap();
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let race = |db: Database, id: String| {
            let gate = gate.clone();
            tokio::spawn(async move {
                gate.wait().await;
                db.restore(id, 1).await
            })
        };
        let (left, right) = tokio::join!(race(a.clone(), x.clone()), race(b.clone(), y.clone()));
        let winner = match (left.unwrap(), right.unwrap()) {
            (Ok(()), Err(e)) if e == "RestoreConflict" => x,
            (Err(e), Ok(())) if e == "RestoreConflict" => y,
            result => panic!("{result:?}"),
        };
        let current = a
            .delete_article(a.delete_preview(winner.clone(), 1).await.unwrap())
            .await
            .unwrap();
        assert_eq!(current.trash_generation, 2);
        assert_eq!(b.purge(vec![first, second], false).await.unwrap(), 1);
        assert_eq!(a.trash_page(None, None).await.unwrap(), vec![current]);
        b.restore(winner.clone(), 2).await.unwrap();
        assert!(a.get_article(winner).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn highlight_delete_after_external_purge_is_not_a_success() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(tmp.path()).unwrap();
        let other = Database::open(tmp.path()).unwrap();
        let h = db
            .list_highlights(serde_json::from_str("{}").unwrap())
            .await
            .unwrap()
            .items
            .remove(0);
        let patch = || UpdateHighlightInput {
            id: h.id.clone(),
            note: Some("\u{85}\u{feff}文字\u{85}".into()),
            color: None,
            tags: None,
        };
        assert_eq!(
            db.update_highlight(0, patch()).await.unwrap().note,
            "\u{feff}文字"
        );
        let preview = other.delete_preview(h.article_id.clone(), 0).await.unwrap();
        let item = other.delete_article(preview).await.unwrap();
        assert_eq!(
            db.delete_highlight(0, h.id.clone()).await.unwrap_err(),
            "StaleGeneration"
        );
        assert_eq!(other.purge(vec![item], false).await.unwrap(), 1);
        assert!(!db.delete_highlight(0, h.id.clone()).await.unwrap());
        assert_eq!(
            db.update_highlight(0, patch()).await.unwrap_err(),
            "NotFound"
        );
    }

    #[tokio::test]
    async fn stale_callbacks_leave_restored_rows_and_pending_untouched() {
        let t = tempfile::tempdir().unwrap();
        let db = Database::open(t.path()).unwrap();
        let other = Database::open(t.path()).unwrap();
        let a = db
            .list_articles(Default::default())
            .await
            .unwrap()
            .items
            .remove(0);
        let id = a.id;
        let h = db
            .list_highlights(serde_json::from_str("{}").unwrap())
            .await
            .unwrap()
            .items
            .remove(0);
        let image = generate_synthetic_stress_image(db.media_root(), 9).unwrap();
        let url = "https://cdn.example.org/image.png".to_string();
        let (ready, start) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let worker = {
            let id = id.clone();
            let url = url.clone();
            let db = db.clone();
            tokio::spawn(async move {
                let p = db.delete_preview(id.clone(), 0).await.unwrap();
                ready.send(p.clone()).unwrap();
                wait.await.unwrap();
                assert_eq!(db.delete_article(p).await.unwrap_err(), "StaleGeneration");
                assert_eq!(
                    db.delete_highlight(0, h.id.clone()).await.unwrap_err(),
                    "StaleGeneration"
                );
                let input=serde_json::from_value(serde_json::json!({"articleId":id,"color":"amber","quote":"正文","prefix":"","suffix":"","paragraphIndex":0,"startOffset":0,"endOffset":2,"expectedContentRevision":1})).unwrap();
                assert_eq!(
                    db.create_highlight(0, input).await.unwrap_err(),
                    "StaleGeneration"
                );
                assert_eq!(
                    db.update_highlight(
                        0,
                        UpdateHighlightInput {
                            id: h.id,
                            color: Some("amber".into()),
                            note: Some("lost".into()),
                            tags: None
                        }
                    )
                    .await
                    .unwrap_err(),
                    "StaleGeneration"
                );
                assert_eq!(db.update_article(0,id.clone(),serde_json::from_str(r#"{"isStarred":false,"title":"old","status":"archive","tags":["x"],"scrollProgress":0.2}"#).unwrap()).await.unwrap_err(),"StaleGeneration");
                let mut image = image;
                image.original_url = url.clone();
                assert_eq!(
                    db.attach_downloaded_media(0, id.clone(), 1, image, MediaJobKind::Manual)
                        .await
                        .unwrap_err(),
                    "StaleGeneration"
                );
                for permanent in [true, false] {
                    assert_eq!(
                        db.record_pending_media_failure(
                            0,
                            id.clone(),
                            1,
                            url.clone(),
                            "err".into(),
                            permanent
                        )
                        .await
                        .unwrap_err(),
                        "StaleGeneration"
                    )
                }
                assert_eq!(
                    db.enqueue_pending_media_rows(
                        0,
                        id.clone(),
                        1,
                        vec!["https://cdn.site.org/other".into()],
                        None,
                        true
                    )
                    .await
                    .unwrap_err(),
                    "StaleGeneration"
                );
            })
        };
        let p = start.await.unwrap();
        let old = other.delete_article(p.clone()).await.unwrap();
        for search in [None, Some("空".into()), Some("kuu".into())] {
            assert_eq!(
                db.list_articles(ArticleListQuery {
                    status: Some("all".into()),
                    search: search.clone(),
                    ..Default::default()
                })
                .await
                .unwrap()
                .total_count,
                0
            );
            assert_eq!(
                db.list_highlights(
                    serde_json::from_value(serde_json::json!({"search":search})).unwrap()
                )
                .await
                .unwrap()
                .total_count,
                0
            );
        }
        other.restore(id.clone(), 1).await.unwrap();
        db.enqueue_pending_media_rows(1, id.clone(), 1, vec![url.clone()], None, false)
            .await
            .unwrap();
        let c = Connection::open(t.path().join("kuu.sqlite")).unwrap();
        let before = schema::children(&c).unwrap();
        let article_before = backup::business_digest(&c, true).unwrap();
        release.send(()).unwrap();
        worker.await.unwrap();
        assert_eq!(article_before, backup::business_digest(&c, true).unwrap());
        assert_eq!(before, schema::children(&c).unwrap());
        let fresh = db
            .delete_article(db.delete_preview(id.clone(), 1).await.unwrap())
            .await
            .unwrap();
        assert_eq!(fresh.trash_generation, 2);
        assert_eq!(other.purge(vec![old], false).await.unwrap(), 0);
        assert_eq!(db.purge(vec![fresh.clone()], true).await.unwrap(), 0);
        c.execute("UPDATE articles SET trashed_at=1", []).unwrap();
        assert_eq!(other.cleanup_trash().await.unwrap(), 1);
        assert!(db.trash_page(None, None).await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn pin_during_precompute_survives_unstar_upgrade_and_restart() {
        check_durable_pin(true).await;
    }

    #[tokio::test]
    async fn library_roundtrip_during_precompute_preserves_standalone_cover() {
        check_durable_pin(false).await;
    }

    async fn check_durable_pin(star: bool) {
        let t = tempfile::tempdir().unwrap();
        let db = Database::open(t.path()).unwrap();
        let id = insert_subscription(&db, subscription(&db).await).await;
        let image = generate_synthetic_stress_image(db.media_root(), 11).unwrap();
        let path = db.media_root().join(&image.original_rel_path);
        let sha = image.sha256.clone();
        db.attach_media_to_article(id.clone(), 1, image)
            .await
            .unwrap();
        if !star {
            let c = Connection::open(&db.inner.db_path).unwrap();
            assert_eq!(
                c.execute("DELETE FROM article_media WHERE article_id=?", [&id])
                    .unwrap(),
                1
            );
            assert!(c
                .prepare("SELECT 1 FROM articles WHERE id=? AND lead_image_hash=?")
                .unwrap()
                .exists([&id, &sha])
                .unwrap());
        }
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let db2 = db.clone();
        let id2 = id.clone();
        let worker = tokio::spawn(async move {
            db2.upgrade_article_full_text_inner(
                0,
                None,
                id2,
                1,
                "完整文章内容".repeat(200),
                String::new(),
                None,
                FullTextMedia::default(),
                None,
                Some(PrecomputeBarrierHook {
                    entered_tx,
                    release_rx,
                }),
            )
            .await
            .unwrap()
        });
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
        })
        .await
        .unwrap();
        let other = Database::open(t.path()).unwrap();
        let mut first_pin = None;
        for enabled in [true, false] {
            let patch = if star {
                serde_json::json!({"isStarred":enabled})
            } else {
                serde_json::json!({"status":if enabled {"library"} else {"inbox"}})
            };
            let art = other
                .update_article(0, id.clone(), serde_json::from_value(patch).unwrap())
                .await
                .unwrap();
            assert!(art.summary.media_pinned_at.is_some() && art.summary.clip_frozen_at.is_none());
            if enabled {
                first_pin = art.summary.media_pinned_at;
            } else {
                assert_eq!(art.summary.media_pinned_at, first_pin);
            }
        }
        drop(other);
        release_tx.send(()).unwrap();
        assert!(worker.await.unwrap().upgraded);
        assert!(!db.can_read_media(sha.clone()).await.unwrap());
        drop(db);
        let db = Database::open(t.path()).unwrap();
        assert!(path.exists());
        assert_eq!(
            db.run_read(move |c| Ok(c
                .query_row("SELECT sha256 FROM article_media_holds", [], |r| r
                    .get::<_, String>(0))
                .unwrap()))
                .await
                .unwrap(),
            sha
        );
    }
    fn clip(url: &str) -> ClipPayload {
        serde_json::from_value(serde_json::json!({
            "url":url, "title":"无标题文章", "contentMarkdown":"首段文字\n\n第二段正文"
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn legacy_manual_source_cannot_be_claimed_or_fetched() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let id = db
            .upsert_clip(ClipOrigin::Manual, clip(""))
            .await
            .unwrap()
            .article
            .summary
            .id;
        let key = id.clone();
        db.run_write(move |conn| {
            conn.execute(
                "UPDATE articles SET canonical_url=?1, original_url=?1 WHERE id=?2",
                params!["https://notes.kuu.local/12345", key],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        for url in [
            "https://notes.kuu.local/12345",
            "https://NOTES.KUU.local/12345/?utm_source=x",
            "https://notes.kuu.local.:443/12345",
            "kuu-local:manual/12345",
        ] {
            assert!(db.check_url_exists(url).await.is_err());
            assert!(crate::media::validate_public_http_url(url).is_err());
            for source in [ClipOrigin::Browser, ClipOrigin::Manual] {
                let mut p = clip(url);
                p.author = Some("forged".into());
                p.tags = Some(vec!["forged".into()]);
                assert!(db.upsert_clip(source, p).await.is_err());
            }
        }
        let saved = db.get_article(id).await.unwrap().unwrap().summary;
        assert!(saved.author.is_none() && saved.tags.is_empty());
    }

    #[tokio::test]
    async fn bad_display_cells_do_not_break_pages_or_annotation_commits() {
        let mem = Connection::open_in_memory().unwrap();
        mem.execute_batch(
            "CREATE TABLE articles(content_markdown TEXT);
            INSERT INTO articles VALUES(NULL),(X'FF'),('ok')",
        )
        .unwrap();
        for rowid in [1, 2] {
            assert_eq!(read_prefix(&mem, rowid).unwrap(), "");
        }
        assert_eq!(read_prefix(&mem, 3).unwrap(), "ok");
        mem.execute_batch("DROP TABLE articles").unwrap();
        assert!(read_prefix(&mem, 1).is_err());

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let id = db
            .upsert_clip(ClipOrigin::Manual, clip(""))
            .await
            .unwrap()
            .article
            .summary
            .id;
        let key = id.clone();
        db.run_write(move |conn| {
            conn.execute(
                "UPDATE articles SET content_markdown=CAST(X'FF' AS TEXT),excerpt='' WHERE id=?1",
                [key],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let page = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(page.items.len() >= 2);
        let bad = page.items.iter().find(|a| a.id == id).unwrap();
        assert_eq!(bad.display_title, "无标题文章");
        assert!(bad.display_excerpt.is_empty());
        let h = db
            .create_highlight(
                0,
                serde_json::from_value(serde_json::json!({
                    "articleId":id,"color":"amber","quote":"首段","prefix":"","suffix":"",
                    "expectedContentRevision":1,"paragraphIndex":0,"startOffset":0,"endOffset":2
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(h.article_display_title, "无标题文章");
        db.update_highlight(
            0,
            UpdateHighlightInput {
                id: h.id,
                color: None,
                note: Some("已保存".into()),
                tags: None,
            },
        )
        .await
        .unwrap();
        let list = db
            .list_highlights(HighlightListQuery {
                article_id: Some(id),
                color: None,
                search: None,
                offset: None,
                limit: None,
            })
            .await
            .unwrap();
        assert_eq!(list.items[0].note, "已保存");
        assert_eq!(list.items[0].article_display_title, "无标题文章");
    }

    #[tokio::test]
    async fn mixed_fts_hits_only_count_visible_articles_and_highlights() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let mut ids = Vec::new();
        for _ in 0..3 {
            let mut p = clip("");
            p.content_markdown = "sharedkeyword霁".into();
            let id = db
                .upsert_clip(ClipOrigin::Manual, p)
                .await
                .unwrap()
                .article
                .summary
                .id;
            db.create_highlight(
                0,
                serde_json::from_value(serde_json::json!({
                    "articleId":id,"color":"amber","quote":"sharedkeyword霁","prefix":"","suffix":"",
                    "expectedContentRevision":1,"paragraphIndex":0,"startOffset":0,"endOffset":14
                }))
                .unwrap(),
            )
            .await
            .unwrap();
            ids.push(id);
        }
        let trashed = ids.pop().unwrap();
        db.delete_article(db.delete_preview(trashed, 0).await.unwrap())
            .await
            .unwrap();
        let hidden = ids.pop().unwrap();
        db.run_write(move |conn| {
            conn.execute("UPDATE articles SET is_stress=1 WHERE id=?1", [hidden])
                .unwrap();
            for table in ["articles_fts", "highlights_fts"] {
                let n: i64 = conn
                    .query_row(
                        &format!(
                            "SELECT COUNT(*) FROM {table} WHERE {table} MATCH 'sharedkeyword'"
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(n, 3);
            }
            Ok(())
        })
        .await
        .unwrap();
        let page = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                search: Some("sharedkeyword".into()),
                exclude_stress: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!((page.total_count, page.items.len()), (1, 1));
        assert_eq!(page.items[0].id, ids[0]);
        let list = db
            .list_highlights(HighlightListQuery {
                article_id: None,
                color: None,
                search: Some("sharedkeyword".into()),
                offset: None,
                limit: None,
            })
            .await
            .unwrap();
        assert_eq!((list.total_count, list.items.len()), (1, 1));
        assert_eq!(list.items[0].article_id, ids[0]);
        for query in [Some("霁".to_string()), None] {
            let articles = db
                .list_articles(ArticleListQuery {
                    status: Some("all".into()),
                    search: query.clone(),
                    ..Default::default()
                })
                .await
                .unwrap();
            let notes = db
                .list_highlights(HighlightListQuery {
                    article_id: None,
                    color: None,
                    search: query.clone(),
                    offset: None,
                    limit: None,
                })
                .await
                .unwrap();
            // The ordinary list also contains the welcome article and its annotation.
            let n = if query.is_some() { 1 } else { 2 };
            assert_eq!((articles.total_count, notes.total_count), (n, n));
            assert_eq!(
                (articles.items.len(), notes.items.len()),
                (n as usize, n as usize)
            );
            assert!(articles.items.iter().any(|a| a.id == ids[0]));
            assert!(notes.items.iter().any(|h| h.article_id == ids[0]));
        }
    }

    #[tokio::test]
    async fn media_access_works_on_v3_without_optional_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let id = db.list_articles(Default::default()).await.unwrap().items[0]
            .id
            .clone();
        let media = generate_synthetic_stress_image(db.media_root(), 4).unwrap();
        let sha = media.sha256.clone();
        assert!(db.attach_media_to_article(id, 1, media).await.unwrap());
        let path = db.inner.db_path.clone();
        drop(db);
        let legacy = Connection::open(&path).unwrap();
        legacy.pragma_update(None, "foreign_keys", false).unwrap();
        legacy.execute_batch(&format!("PRAGMA legacy_alter_table=ON; DROP TABLE article_media_holds; DROP INDEX idx_media_sha_article; ALTER TABLE articles RENAME TO new_v4; {1} INSERT INTO articles(rowid,{0}) SELECT rowid,{0} FROM new_v4; DROP TABLE new_v4; PRAGMA user_version=3;",schema::COLUMNS,schema::LEGACY)).unwrap();
        drop(legacy);
        let conn = open_readonly_connection(&path).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
        let legacy_access = "SELECT EXISTS(SELECT 1 FROM article_media m JOIN articles a ON a.id=m.article_id WHERE a.is_stress=0 AND m.sha256=?1)";
        assert!(conn
            .query_row(legacy_access, [&sha], |r| r.get::<_, bool>(0))
            .unwrap());
        assert!(!conn
            .query_row(legacy_access, ["absent"], |r| r.get::<_, bool>(0))
            .unwrap());
        drop(conn);
        let db = Database::open(dir.path()).unwrap();
        let uri = format!("kuu-media://localhost/preview/{sha}")
            .parse()
            .unwrap();
        assert_eq!(
            crate::media_response(Some(db.clone()), &uri).await.status(),
            200
        );
        assert_eq!(open_readonly_connection(&path).unwrap().query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('idx_media_sha_article','idx_visible_cover')",[],|r|r.get::<_,i64>(0)).unwrap(),2);
    }

    #[tokio::test]
    async fn media_header_and_assets_share_a_snapshot_across_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let id = db.list_articles(Default::default()).await.unwrap().items[0]
            .id
            .clone();
        let media = generate_synthetic_stress_image(db.media_root(), 3).unwrap();
        assert!(db
            .attach_media_to_article(id.clone(), 1, media.clone())
            .await
            .unwrap());
        let path = db.inner.db_path.clone();
        let first=db.read_media_snapshot(id.clone(),move || {
            Connection::open(path).unwrap().execute_batch("BEGIN IMMEDIATE; UPDATE articles SET content_revision=2, lead_image_hash=NULL; DELETE FROM article_media; COMMIT;").unwrap();
        }).await.unwrap().unwrap();
        assert_eq!(first.content_revision, 1);
        assert_eq!(first.media_map[&media.original_url].sha256, media.sha256);
        let next = db.get_article_media(id).await.unwrap().unwrap();
        assert_eq!(next.content_revision, 2);
        assert!(next.media_map.is_empty());
    }

    #[tokio::test]
    async fn slow_manual_cannot_replace_retry_winner_or_split_cover() {
        let dir = tempfile::tempdir().unwrap();
        let first = Database::open(dir.path()).unwrap();
        let retry = Database::open(dir.path()).unwrap();
        let url = "https://example.org/race.png";
        let mut p = clip("https://example.org/race");
        p.images = Some(vec![serde_json::from_value(
            serde_json::json!({"originalUrl":url}),
        )
        .unwrap()]);
        let id = first
            .upsert_clip(ClipOrigin::Browser, p)
            .await
            .unwrap()
            .article
            .summary
            .id;
        // Both preflights pass before either simulated download completes.
        for (db, kind) in [
            (&first, MediaJobKind::Manual),
            (&retry, MediaJobKind::ManualRetry),
        ] {
            assert_eq!(
                db.check_media_download_eligibility(0, id.clone(), 1, url.into(), kind, i64::MAX)
                    .await
                    .unwrap(),
                MediaDownloadEligibility::Proceed
            );
        }
        let mut slow = generate_synthetic_stress_image(first.media_root(), 1).unwrap();
        let mut winner = generate_synthetic_stress_image(first.media_root(), 2).unwrap();
        slow.original_url = url.into();
        winner.original_url = url.into();
        assert_ne!(slow.sha256, winner.sha256);
        assert!(retry
            .attach_downloaded_media(0, id.clone(), 1, winner.clone(), MediaJobKind::ManualRetry)
            .await
            .unwrap());
        // Even a redundant pending row cannot authorize overwriting a winner.
        let key = id.clone();
        first
            .run_write(move |conn| {
                conn.execute(
                    "INSERT INTO article_pending_media
                 (article_id, content_revision, original_url, created_at) VALUES (?1, 1, ?2, 0)",
                    params![key, url],
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        assert!(!first
            .attach_downloaded_media(0, id.clone(), 1, slow.clone(), MediaJobKind::Manual)
            .await
            .unwrap());
        let saved = first.get_article_media(id.clone()).await.unwrap().unwrap();
        assert_eq!(saved.media_map[url].sha256, winner.sha256);
        assert_eq!(saved.lead_image_hash.as_ref(), Some(&winner.sha256));
        first
            .run_read(move |conn| {
                let count: i64 = conn
                    .query_row(
                        "SELECT (SELECT COUNT(*) FROM article_pending_media WHERE article_id=?1) +
                        (SELECT COUNT(*) FROM media_assets WHERE sha256=?2)",
                        params![id, slow.sha256],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 0);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn internal_image_urls_never_consume_clip_budget_or_pending_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let mut p = clip("https://example.org/images");
        let valid = "https://example.org/last.png";
        let urls = (0..MAX_CLIP_IMAGES_PER_ARTICLE)
            .map(|i| format!("https://NOTES.kuu.local./{i}/?utm_source=x"))
            .chain(["kuu-local:manual/img".into(), valid.into()]);
        p.images = Some(
            urls.map(|url| serde_json::from_value(serde_json::json!({"originalUrl":url})).unwrap())
                .collect(),
        );
        let saved = db.upsert_clip(ClipOrigin::Browser, p).await.unwrap();
        assert_eq!(saved.queue_urls, [valid]);
        db.run_read(move |conn| {
            let rows: (i64, String) = conn.query_row(
                "SELECT count(*), min(original_url) FROM article_pending_media WHERE article_id=?1",
                [saved.article.summary.id], |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            assert_eq!(rows, (1, valid.into()));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn concurrent_manual_retries_commit_only_the_first_mapping() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let second = Database::open(dir.path()).unwrap();
        let url = "https://example.com/retry.png";
        let mut p = clip("");
        p.images = Some(vec![serde_json::from_value(
            serde_json::json!({"originalUrl":url}),
        )
        .unwrap()]);
        let id = db
            .upsert_clip(ClipOrigin::Manual, p)
            .await
            .unwrap()
            .article
            .summary
            .id;
        let mut a = generate_synthetic_stress_image(db.media_root(), 1).unwrap();
        let mut b = generate_synthetic_stress_image(db.media_root(), 2).unwrap();
        a.original_url = url.into();
        b.original_url = url.into();
        assert_ne!(a.sha256, b.sha256);
        let retry = MediaJobKind::ManualRetry;
        let (x, y) = tokio::join!(
            db.attach_downloaded_media(0, id.clone(), 1, a.clone(), retry.clone()),
            second.attach_downloaded_media(0, id.clone(), 1, b.clone(), retry.clone())
        );
        let won = x.unwrap();
        assert_ne!(won, y.unwrap());
        let (winner, loser) = if won { (a, b) } else { (b, a) };
        let key = id.clone();
        db.run_write(move |conn| {
            conn.execute("INSERT INTO article_pending_media(article_id,content_revision,original_url,created_at) VALUES(?1,1,?2,0)",params![key,url]).unwrap();
            Ok(())
        }).await.unwrap();
        assert!(!db
            .attach_downloaded_media(0, id.clone(), 1, loser, retry)
            .await
            .unwrap());
        assert_eq!(
            db.get_article_media(id).await.unwrap().unwrap().media_map[url].sha256,
            winner.sha256
        );
    }

    #[tokio::test]
    async fn hidden_guid_with_changed_url_skips_only_that_entry() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let now = Utc::now().timestamp_millis();
        let (feed_a, dup_a) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://a.example.com/rss.xml".into(),
                canonical_feed_url: "https://a.example.com/rss.xml".into(),
                site_url: Some("https://a.example.com".into()),
                title: "Feed A".into(),
                description: String::new(),
                folder: "Tech".into(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();
        assert!(!dup_a);

        let entry = |guid: &str, url: &str| RssIngestArticle {
            feed_id: feed_a.id.clone(),
            guid: guid.into(),
            original_url: url.into(),
            canonical_url: url.into(),
            title: "共享文章标题".into(),
            author: Some("Alice".into()),
            site_name: Some("Feed A".into()),
            published_at: None,
            excerpt: "摘要A".into(),
            content_markdown: "共享文章初始正文，包含特异字：曌。".into(),
            content_html: String::new(),
            clipped_at: now - 2000,
            pending_image_urls: Vec::new(),
            referrer_url: None,
            initial_pending_retry_at: 0,
        };
        assert!(matches!(
            db.upsert_rss_item(entry("one", "https://a.example.com/1"), false)
                .await
                .unwrap(),
            RssUpsertOutcome::Inserted { .. }
        ));
        db.run_write(|conn| {
            conn.execute("UPDATE articles SET is_stress=1", []).unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert!(matches!(
            db.upsert_rss_item(entry("one", "https://a.example.com/2"), false)
                .await
                .unwrap(),
            RssUpsertOutcome::SkippedConflict
        ));
        assert!(matches!(
            db.upsert_rss_item(entry("two", "https://a.example.com/2"), false)
                .await
                .unwrap(),
            RssUpsertOutcome::Inserted { .. }
        ));
    }

    #[tokio::test]
    async fn manual_origin_and_internal_urls_cannot_be_forged() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let a = db.upsert_clip(ClipOrigin::Manual, clip("")).await.unwrap();
        let b = db.upsert_clip(ClipOrigin::Manual, clip("")).await.unwrap();
        assert_ne!(
            a.article.summary.canonical_url,
            b.article.summary.canonical_url
        );
        assert!(a.article.summary.original_url.is_empty());
        assert_eq!(a.article.summary.source_type, "manual");
        for url in [
            "https:bad",
            "ftp://test.com",
            "kuu-local:manual/abc",
            "http://a:b@test.com",
        ] {
            assert!(db.upsert_clip(ClipOrigin::Manual, clip(url)).await.is_err());
        }
        for source in ["rss", "clip"] {
            let mut payload = clip("https://example.com");
            payload.source_type = Some(source.into());
            assert!(db.upsert_clip(ClipOrigin::Manual, payload).await.is_err());
        }
        let mut forced = clip("");
        forced.force_overwrite = Some(true);
        assert!(db.upsert_clip(ClipOrigin::Manual, forced).await.is_err());
        assert!(db.upsert_clip(ClipOrigin::Browser, clip("")).await.is_err());
    }

    #[tokio::test]
    async fn display_fields_do_not_change_body_revision_title_or_raw_fts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let mut p = clip("https://example.com/derived");
        p.excerpt = Some("[摘要](https://rawurl.example)\n![图](img)  正文".into());
        let article = db
            .upsert_clip(ClipOrigin::Browser, p)
            .await
            .unwrap()
            .article;
        let id = article.summary.id.clone();
        assert_eq!(article.summary.display_title, "首段文字");
        assert_eq!(article.summary.display_excerpt, "摘要 正文");
        let page = db
            .list_articles(ArticleListQuery {
                search: Some("首段文字".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(page.items[0].display_title, article.summary.display_title);
        let h = db
            .create_highlight(
                0,
                serde_json::from_value(serde_json::json!({
                    "articleId":id,"color":"amber","quote":"首段","prefix":"","suffix":"",
                    "expectedContentRevision":1,"paragraphIndex":0,"startOffset":0,"endOffset":2
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(h.article_display_title, "首段文字");
        let list = db
            .list_highlights(HighlightListQuery {
                article_id: Some(id.clone()),
                color: None,
                search: None,
                limit: None,
                offset: None,
            })
            .await
            .unwrap();
        assert_eq!(list.items[0].article_display_title, "首段文字");
        assert_eq!(list.items[0].article_title.as_deref(), Some("无标题文章"));
        let star = db
            .update_article(
                0,
                id.clone(),
                serde_json::from_value(serde_json::json!({"isStarred":true})).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(star.summary.title, "无标题文章");
        assert_eq!(star.summary.content_revision, 1);
        assert_eq!(star.content_markdown, article.content_markdown);
        let renamed = db
            .update_article(
                0,
                id,
                serde_json::from_value(serde_json::json!({"title":"新标题"})).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(renamed.summary.display_title, "新标题");
        let raw = article.summary.excerpt;
        db.run_read(move |conn| {
            let tokens: String = conn
                .query_row(
                    "SELECT excerpt_tokens FROM articles_fts WHERE rowid=?1",
                    [article.summary.rowid],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tokens, tokenize_to_index_string(&raw));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[test]
    fn text_blob_prefix_is_bounded_utf8_and_snapshot_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefix.sqlite");
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE articles(content_markdown TEXT NOT NULL);
            INSERT INTO articles VALUES(''),('old');",
            )
            .unwrap();
        let long = "x".repeat(8191) + "文" + &"z".repeat(100_000);
        writer
            .execute("INSERT INTO articles VALUES(?1)", [long])
            .unwrap();
        let reader = open_readonly_connection(&path).unwrap();
        let tx = reader.unchecked_transaction().unwrap();
        assert_eq!(read_prefix(&tx, 1).unwrap(), "");
        writer
            .execute(
                "UPDATE articles SET content_markdown='new' WHERE rowid=2",
                [],
            )
            .unwrap();
        assert_eq!(read_prefix(&tx, 2).unwrap(), "old");
        assert_eq!(read_prefix(&tx, 3).unwrap().len(), 8191);
        drop(tx);
        assert_eq!(read_prefix(&reader, 2).unwrap(), "new");
        assert_eq!(first_sentence("![截断](https://example.org"), "图片文章");
        assert_eq!(first_sentence("[可读](https://example.org"), "可读");
        assert_eq!(
            build_excerpt("![图](x)\n[文章](https://url)\n  下一行", None),
            "文章 下一行"
        );
    }

    #[tokio::test]
    async fn reader_settings_preserve_unknown_fields_and_reject_bad_json_and_patches() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        db.run_write(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO settings VALUES('reader_settings',?1)",
                [json!({"future":{"v":1},"picgoUploader":"keep","fontSize":16}).to_string()],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        for patch in [
            json!(null),
            json!([]),
            json!({"theme":"red"}),
            json!({"lineHeight":4}),
            json!({"fontSize":"18"}),
            json!({"picgoUploader":"reset"}),
            json!({"future":2}),
            json!({"paperGrain":0}),
        ] {
            assert!(db.update_settings(patch).await.is_err());
        }
        let (a, b) = tokio::join!(
            db.update_settings(json!({"theme":"stone"})),
            db.update_settings(json!({"fontSize":20}))
        );
        a.unwrap();
        b.unwrap();
        db.run_write(|conn| {
            assert_eq!(
                Database::settings_json(conn)?,
                json!({"future":{"v":1},"picgoUploader":"keep","fontSize":20,"theme":"stone"})
            );
            for broken in ["{", "null", "[]"] {
                conn.execute(
                    "UPDATE settings SET value_json=?1 WHERE key='reader_settings'",
                    [broken],
                )
                .unwrap();
                assert!(Database::settings_json(conn).is_err());
            }
            Ok(())
        })
        .await
        .unwrap();
        assert!(db.update_settings(json!({"theme":"ink"})).await.is_err());
    }

    #[tokio::test]
    async fn retry_requires_original_due_uncached_pending_while_initial_manual_does_not() {
        use MediaDownloadEligibility::*;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let url = "https://example.com/a.png";
        let mut p = clip("https://example.com/post");
        p.images = Some(vec![serde_json::from_value(
            serde_json::json!({"originalUrl":url}),
        )
        .unwrap()]);
        let id = db
            .upsert_clip(ClipOrigin::Browser, p)
            .await
            .unwrap()
            .article
            .summary
            .id;
        let check = |kind, link: &str, now| {
            db.check_media_download_eligibility(0, id.clone(), 1, link.to_owned(), kind, now)
        };
        assert_eq!(
            check(MediaJobKind::Manual, "other", 0).await.unwrap(),
            Proceed
        );
        assert_eq!(
            check(MediaJobKind::ManualRetry, "other", 0).await.unwrap(),
            Skip
        );
        assert_eq!(
            db.check_media_download_eligibility(
                0,
                id.clone(),
                2,
                url.into(),
                MediaJobKind::ManualRetry,
                0
            )
            .await
            .unwrap(),
            AbortStaleRevision
        );
        assert_eq!(
            check(MediaJobKind::ManualRetry, url, i64::MAX)
                .await
                .unwrap(),
            Proceed
        );
        db.record_pending_media_failure(0, id.clone(), 1, url.into(), "retry".into(), false)
            .await
            .unwrap();
        assert_eq!(
            check(MediaJobKind::ManualRetry, url, 0).await.unwrap(),
            Skip
        );
        db.record_pending_media_failure(0, id.clone(), 1, url.into(), "stop".into(), true)
            .await
            .unwrap();
        assert_eq!(
            check(MediaJobKind::ManualRetry, url, i64::MAX)
                .await
                .unwrap(),
            Skip
        );
        assert!(db
            .upsert_clip(ClipOrigin::Browser, clip("https://example.com/post"))
            .await
            .unwrap()
            .queue_urls
            .is_empty());
        let mut media = generate_synthetic_stress_image(db.media_root(), 4).unwrap();
        media.original_url = url.into();
        db.attach_media_to_article(id.clone(), 1, media)
            .await
            .unwrap();
        assert_eq!(
            check(MediaJobKind::ManualRetry, url, i64::MAX)
                .await
                .unwrap(),
            Skip
        );
    }

    #[tokio::test]
    async fn author_filled_between_precompute_and_upgrade_is_searchable() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let item = subscription(&db).await;
        let id = insert_subscription(&db, item).await;
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let writer = db.clone();
        let task = tokio::spawn(async move {
            writer
                .upgrade_article_full_text_inner(
                    0,
                    None,
                    id,
                    1,
                    "这是一篇完整的订阅文章。".repeat(100),
                    String::new(),
                    None,
                    FullTextMedia::default(),
                    None,
                    Some(PrecomputeBarrierHook {
                        entered_tx,
                        release_rx,
                    }),
                )
                .await
        });
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        })
        .await
        .unwrap();
        let mut p = clip("https://example.com/post");
        p.author = Some("UniqueAuthor".into());
        let dup = db.upsert_clip(ClipOrigin::Browser, p).await.unwrap();
        assert_eq!(dup.article.summary.source_type, "rss");
        release_tx.send(()).unwrap();
        let result = task.await.unwrap().unwrap();
        assert!(!result.upgraded);
        assert_eq!(result.reason.as_deref(), Some("ArticleFrozen"));
        assert_eq!(result.article.summary.content_revision, 1);
        assert_eq!(result.article.content_markdown, "摘要");
        let rowid = result.article.summary.rowid;
        db.run_read(move |conn| {
            let tokens: String = conn.query_row("SELECT author_tokens FROM articles_fts WHERE rowid=?1 AND articles_fts MATCH 'uniqueauthor'", [rowid], |r| r.get(0)).unwrap();
            assert_eq!(tokens, tokenize_to_index_string("UniqueAuthor"));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn stress_is_hidden_from_direct_access_writes_and_every_query_mode() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (id, hid, url) = db.run_write(|conn| {
            conn.execute("UPDATE articles SET is_stress=1", []).unwrap();
            Ok(conn.query_row("SELECT a.id,h.id,a.canonical_url FROM articles a JOIN highlights h ON h.article_id=a.id", [],
                |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?))).unwrap())
        }).await.unwrap();
        for search in [None, Some("Kuu".to_string()), Some("文".to_string())] {
            for exclude_stress in [None, Some(false), Some(true)] {
                let list = db
                    .list_articles(ArticleListQuery {
                        search: search.clone(),
                        exclude_stress,
                        status: Some("all".into()),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                assert!(list.items.is_empty() && list.total_count == 0);
            }
            let list = db
                .list_highlights(HighlightListQuery {
                    article_id: None,
                    color: None,
                    search,
                    limit: None,
                    offset: None,
                })
                .await
                .unwrap();
            assert!(list.items.is_empty() && list.total_count == 0);
        }
        assert!(db.get_article(id.clone()).await.unwrap().is_none());
        assert!(db.get_article_media(id.clone()).await.unwrap().is_none());
        assert!(db
            .get_article_for_full_text_check(id.clone())
            .await
            .unwrap()
            .is_none());
        assert!(db.check_url_exists(&url).await.unwrap().is_none());
        assert!(db
            .upsert_clip(ClipOrigin::Browser, clip(&url))
            .await
            .unwrap_err()
            .contains("暂时无法保存"));
        assert!(db
            .update_article(
                0,
                id.clone(),
                serde_json::from_value(serde_json::json!({"title":"no"})).unwrap()
            )
            .await
            .is_err());
        assert!(db
            .update_highlight(
                0,
                UpdateHighlightInput {
                    id: hid.clone(),
                    color: None,
                    note: Some("no".into()),
                    tags: None
                }
            )
            .await
            .is_err());
        assert!(!db.delete_highlight(0, hid).await.unwrap());
        assert!(db.delete_preview(id.clone(), 0).await.is_err());
        assert_eq!(
            db.check_media_download_eligibility(0, id, 1, "img".into(), MediaJobKind::Manual, 0)
                .await
                .unwrap(),
            MediaDownloadEligibility::AbortStaleRevision
        );
    }

    #[tokio::test]
    async fn media_protocol_checks_indexed_visible_references_and_never_caches() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let media = generate_synthetic_stress_image(db.media_root(), 6).unwrap();
        let sha = media.sha256.clone();
        let uri = |variant: &str| {
            format!("kuu-media://localhost/{variant}/{sha}")
                .parse()
                .unwrap()
        };
        let preview = uri("preview");
        let original = uri("original");
        for (url, code) in [(&preview, 503), (&uri("unknown"), 400)] {
            let response = crate::media_response(None, url).await;
            assert_eq!(response.status(), code);
            assert_eq!(response.headers()["Cache-Control"], "no-store");
        }
        let id = db.list_articles(Default::default()).await.unwrap().items[0]
            .id
            .clone();
        db.attach_media_to_article(id, 1, media.clone())
            .await
            .unwrap();
        db.run_write(|conn| {
            conn.execute("UPDATE articles SET is_stress=1", []).unwrap();
            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {MEDIA_ACCESS_SQL}"))
                .unwrap();
            let plan = stmt
                .query_map(["sha"], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            eprintln!("{plan}");
            assert!(
                plan.contains("idx_media_sha_article") && plan.contains("idx_visible_cover"),
                "{plan}"
            );
            Ok(())
        })
        .await
        .unwrap();
        let denied = crate::media_response(Some(db.clone()), &preview).await;
        assert_eq!(denied.status(), 404);
        assert_eq!(denied.headers()["Cache-Control"], "no-store");
        let shared = db
            .upsert_clip(ClipOrigin::Manual, clip(""))
            .await
            .unwrap()
            .article
            .summary
            .id;
        db.attach_media_to_article(shared, 1, media).await.unwrap();
        db.run_write(|conn| {
            conn.execute(
                "UPDATE articles SET lead_image_hash=NULL WHERE is_stress=0",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        for url in [&preview, &original] {
            let response = crate::media_response(Some(db.clone()), url).await;
            assert_eq!(response.status(), 200);
            assert!(!response.body().is_empty());
            assert_eq!(response.headers()["Cache-Control"], "no-store");
        }
        let cover = sha.clone();
        db.run_write(move |conn| {
            conn.execute("UPDATE articles SET lead_image_hash=?1 WHERE is_stress=0",[cover]).unwrap();
            conn.execute("DELETE FROM article_media WHERE article_id IN (SELECT id FROM articles WHERE is_stress=0)",[]).unwrap();
            Ok(())
        }).await.unwrap();
        assert!(db.can_read_media(sha).await.unwrap());
    }

    #[tokio::test]
    async fn protects_empty_clip_user_edits_tags_and_keeps_fts_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        // Rejects empty markdown
        let empty = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://example.com/empty".into(),
                title: "Empty".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "   ".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: None,
                images: None,
                force_overwrite: None,
            })
            .await;
        assert!(empty.is_err());

        let res1 = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://mp.weixin.qq.com/s?__biz=MzA1&mid=1&idx=1&sn=abc&scene=21".into(),
                title: "邸报与本地优先阅读器".into(),
                author: Some("Tim".into()),
                site_name: Some("微信公众号".into()),
                published_at: None,
                excerpt: None,
                content_markdown: "本地优先的 SQLite WAL 与禅意排版让长文阅读无比顺滑。".into(),
                content_html: None,
                tags: Some(vec!["RSS".into(), "__kuu_stress__".into()]),
                status: Some("inbox".into()),
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: None,
            })
            .await
            .unwrap();
        assert!(!res1.deduplicated);

        // User edits title -> marks user_edited = 1 & updates FTS (source markdown remains immutable)
        let edited = db
            .update_article(
                0,
                res1.article.summary.id.clone(),
                UpdateArticlePatch {
                    title: Some("修订后的禅意阅读器笔记".into()),
                    status: None,
                    is_starred: None,
                    tags: None,
                    scroll_progress: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(edited.summary.title, "修订后的禅意阅读器笔记");

        // Re-clipping same URL preserves user edits & existing tags
        let res2 = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://mp.weixin.qq.com/s?__biz=MzA1&mid=1&idx=1&sn=abc&chksm=999#rd".into(),
                title: "原标题再次剪存".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "未修剪的原始长文".into(),
                content_html: None,
                tags: None,
                status: Some("inbox".into()),
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: None,
            })
            .await
            .unwrap();
        assert!(res2.deduplicated);
        assert!(res2.preserved_user_edits);
        assert_eq!(res2.article.summary.title, "修订后的禅意阅读器笔记");
        assert_eq!(
            res2.article.content_markdown,
            "本地优先的 SQLite WAL 与禅意排版让长文阅读无比顺滑。"
        );
        assert!(res2.article.summary.tags.contains(&"RSS".to_string()));
        // Preserves existing author in FTS too!
        let by_author = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                search: Some("Tim".into()),
                tag: None,
                offset: Some(0),
                limit: Some(20),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(by_author.items.iter().any(|a| a.id == res1.article.summary.id));

        // Searching updated title hits FTS
        let by_new_title = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                search: Some("禅意阅读器笔记".into()),
                tag: None,
                offset: Some(0),
                limit: Some(20),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(by_new_title.items.iter().any(|a| a.id == res1.article.summary.id));

        // Stress cleanup NEVER deletes user article even if it has a "__kuu_stress__" tag!
        let removed = db.clear_stress_dataset().await.unwrap();
        assert_eq!(removed, 0);
        assert!(db.get_article(res1.article.summary.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn stress_dataset_production_fts_and_concurrent_write_burst_pass() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let seeded = db.seed_stress_dataset().await.unwrap();
        assert_eq!(seeded.articles_created, 5000);
        assert_eq!(seeded.highlights_created, 5000);
        assert_eq!(seeded.images_created, 30);

        // Verify all 100 long-article highlights exist verbatim in the long article markdown
        assert!(db
            .get_article(seeded.long_article_id.clone())
            .await
            .unwrap()
            .is_none());
        let hls = db
            .list_highlights(HighlightListQuery {
                article_id: Some(seeded.long_article_id.clone()),
                color: None,
                search: None,
                limit: Some(200),
                offset: Some(0),
            })
            .await
            .unwrap();
        assert_eq!(hls.total_count, 0);
        db.run_read(move |conn| {
            let (count, matches): (i64,i64) = conn.query_row(
                "SELECT COUNT(*), SUM(instr(a.content_markdown,h.quote)>0)
                 FROM highlights h JOIN articles a ON a.id=h.article_id WHERE a.id=?1 AND a.is_stress=1",
                [seeded.long_article_id], |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
            assert_eq!((count,matches),(100,100));
            Ok(())
        }).await.unwrap();

        let fts = db.run_fts_benchmark().await.unwrap();
        assert!(
            fts.p95_ms < 100.0,
            "Production FTS5 P95 too high: {:.2}ms",
            fts.p95_ms
        );
        assert!(fts.total_hits > 0);

        // 100 independent concurrent producer tasks hitting single-writer queue
        let burst = db.run_write_burst_benchmark().await.unwrap();
        assert_eq!(burst.inserted_count, 100);

        let removed = db.clear_stress_dataset().await.unwrap();
        assert_eq!(removed, 5100);
    }

    #[tokio::test]
    async fn v1_schema_upgrades_cleanly_to_v2_and_realigns_fts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("kuu.sqlite");

        // Build an authentic v1 database WITHOUT is_stress, user_edited, end_paragraph_index,
        // and with deliberately misaligned FTS rowid (999 vs 1)!
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE articles (
                    id TEXT PRIMARY KEY,
                    canonical_url TEXT NOT NULL UNIQUE,
                    original_url TEXT NOT NULL,
                    title TEXT NOT NULL,
                    author TEXT,
                    site_name TEXT,
                    published_at TEXT,
                    clipped_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    status TEXT NOT NULL DEFAULT 'inbox',
                    source_type TEXT NOT NULL DEFAULT 'clip',
                    excerpt TEXT NOT NULL DEFAULT '',
                    content_markdown TEXT NOT NULL,
                    content_html TEXT NOT NULL DEFAULT '',
                    word_count INTEGER NOT NULL DEFAULT 0,
                    reading_time_min INTEGER NOT NULL DEFAULT 1,
                    tags_json TEXT NOT NULL DEFAULT '[]',
                    lead_image_hash TEXT,
                    is_starred INTEGER NOT NULL DEFAULT 0,
                    scroll_progress REAL NOT NULL DEFAULT 0.0,
                    obsidian_article_path TEXT,
                    obsidian_notes_path TEXT,
                    obsidian_synced_at INTEGER
                );
                CREATE TABLE highlights (
                    id TEXT PRIMARY KEY,
                    article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
                    color TEXT NOT NULL DEFAULT 'amber',
                    quote TEXT NOT NULL,
                    prefix TEXT NOT NULL DEFAULT '',
                    suffix TEXT NOT NULL DEFAULT '',
                    paragraph_index INTEGER NOT NULL DEFAULT 0,
                    start_offset INTEGER NOT NULL DEFAULT 0,
                    end_offset INTEGER NOT NULL DEFAULT 0,
                    note TEXT NOT NULL DEFAULT '',
                    tags_json TEXT NOT NULL DEFAULT '[]',
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE VIRTUAL TABLE articles_fts USING fts5(
                    article_id UNINDEXED, title_tokens, excerpt_tokens, content_tokens, author_tokens, tokenize='unicode61'
                );
                CREATE VIRTUAL TABLE highlights_fts USING fts5(
                    highlight_id UNINDEXED, article_id UNINDEXED, quote_tokens, note_tokens, tokenize='unicode61'
                );
                INSERT INTO articles (id, canonical_url, original_url, title, clipped_at, updated_at, content_markdown)
                VALUES ('legacy-1', 'https://example.com/legacy', 'https://example.com/legacy', '旧版人工修订文章', 1000, 2000, '旧版保留正文内容');
                INSERT INTO articles (id, canonical_url, original_url, title, author, site_name, clipped_at, updated_at, content_markdown, tags_json)
                VALUES ('legacy-stress', 'https://stress.kuu.local/long-article-50k', 'https://stress.kuu.local/long-article-50k', '旧压测', 'Kuu Bench', 'stress.kuu.local', 1000, 1000, '旧压测正文', '[\"__kuu_stress__\"]');
                INSERT INTO articles (id, canonical_url, original_url, title, author, site_name, clipped_at, updated_at, content_markdown, tags_json)
                VALUES ('legacy-user-same-host', 'https://stress.kuu.local/my-real-note', 'https://stress.kuu.local/my-real-note', '同域名真实笔记', 'Tim', 'custom', 1000, 1000, '绝不可误删', '[\"个人\"]');
                INSERT INTO articles_fts (rowid, article_id, title_tokens, excerpt_tokens, content_tokens, author_tokens)
                VALUES (999, 'legacy-1', '旧版', '', '误配', '');
                INSERT INTO highlights (id, article_id, color, quote, paragraph_index, start_offset, end_offset, note, created_at, updated_at)
                VALUES ('legacy-hl', 'legacy-1', 'amber', '保留正文', 3, 0, 4, '旧笔记', 1000, 1000);
                INSERT INTO highlights_fts (rowid, highlight_id, article_id, quote_tokens, note_tokens)
                VALUES (888, 'legacy-hl', 'legacy-1', '错位', '旧笔记');",
            )
            .unwrap();
        }

        // Opening with v2 migrations must succeed and realign FTS + legacy flags
        let db = Database::open(dir.path()).unwrap();

        // Direct SQL verification that BOTH FTS tables align 1-to-1 with primary table rowids (no LIKE masking!)
        {
            let verify_conn = Connection::open(&db_path).unwrap();
            let art_fts_aligned: i64 = verify_conn
                .query_row(
                    "SELECT COUNT(*) FROM articles_fts f CROSS JOIN articles a ON a.rowid = f.rowid
                     WHERE articles_fts MATCH '\"修订\"' AND a.id = 'legacy-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(art_fts_aligned, 1, "articles_fts rowid must align with articles.rowid");

            let hl_fts_aligned: i64 = verify_conn
                .query_row(
                    "SELECT COUNT(*) FROM highlights_fts f CROSS JOIN highlights h ON h.rowid = f.rowid
                     JOIN articles a ON a.id=h.article_id AND a.is_stress=0
                     WHERE highlights_fts MATCH '\"保留\"' AND h.id = 'legacy-hl'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(hl_fts_aligned, 1, "highlights_fts rowid must align with highlights.rowid");
        }

        // Normal clip must refuse colliding with an active stress record
        let collide = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://stress.kuu.local/long-article-50k".into(),
                title: "试图撞库".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "不应继承 is_stress".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: None,
                images: None,
                force_overwrite: None,
            })
            .await;
        assert!(collide.is_err());

        // Legacy edited article (updated_at > clipped_at) must be protected on re-clip
        let reclip = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://example.com/legacy".into(),
                title: "试图覆盖".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "被覆盖的正文".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: None,
                images: None,
                force_overwrite: None,
            })
            .await
            .unwrap();
        assert!(reclip.preserved_user_edits);
        assert_eq!(reclip.article.content_markdown, "旧版保留正文内容");

        // Legacy highlight end_paragraph_index backfilled to paragraph_index (3)
        let hls = db
            .list_highlights(HighlightListQuery {
                article_id: Some("legacy-1".into()),
                color: None,
                search: None,
                limit: Some(10),
                offset: Some(0),
            })
            .await
            .unwrap();
        assert_eq!(hls.items[0].end_paragraph_index, 3);

        // Only authentic legacy stress row is cleared; both legacy-1 AND same-host real user note survive!
        let cleared = db.clear_stress_dataset().await.unwrap();
        assert_eq!(cleared, 1);
        assert!(db.get_article("legacy-1".into()).await.unwrap().is_some());
        assert!(db
            .get_article("legacy-user-same-host".into())
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn double_stress_seed_preserves_all_30_readable_images() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let _first = db.seed_stress_dataset().await.unwrap();
        let second = db.seed_stress_dataset().await.unwrap();
        let detail = db.run_read(move |conn| load_article_media_map_conn(conn, &second.long_article_id)).await.unwrap();
        assert_eq!(detail.len(), 30);

        for asset in detail.values() {
            let (bytes, mime) =
                crate::media::read_cached_media_bytes(db.media_root(), "preview", &asset.sha256)
                    .expect("Every stress image must remain readable after seeding twice");
            assert!(!bytes.is_empty());
            assert_eq!(mime, "image/jpeg");
        }
    }

    #[tokio::test]
    async fn create_update_and_delete_highlight_removes_from_table_and_fts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let articles = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                offset: Some(0),
                limit: Some(10),
                ..Default::default()
            })
            .await
            .unwrap();
        let article_id = articles.items[0].id.clone();

        let created = db
            .create_highlight(
                0,
                CreateHighlightInput {
                    article_id: article_id.clone(),
                    color: "sage".into(),
                    quote: "可随时删除的测试高亮句子".into(),
                    prefix: "".into(),
                    suffix: "".into(),
                    paragraph_index: 2,
                    end_paragraph_index: Some(2),
                    start_offset: 0,
                    end_offset: 12,
                    note: Some("初始批注关键词ALPHA".into()),
                    tags: None,
                    expected_content_revision: Some(1),
                },
            )
            .await
            .unwrap();

        // Capture exact SQLite rowid to verify direct highlights_fts integrity (no JOIN masking)
        let raw_conn = Connection::open(dir.path().join("kuu.sqlite")).unwrap();
        let hl_rowid: i64 = raw_conn
            .query_row(
                "SELECT rowid FROM highlights WHERE id = ?1 AND EXISTS (SELECT 1 FROM articles WHERE id=highlights.article_id AND is_stress=0)",
                params![created.id],
                |r| r.get(0),
            )
            .unwrap();
        let fts_count_initial: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM highlights_fts WHERE rowid = ?1",
                params![hl_rowid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_count_initial, 1);

        // Update color + note and verify FTS reindexes cleanly (new keyword hits, old keyword gone)
        let updated = db
            .update_highlight(
                0,
                UpdateHighlightInput {
                    id: created.id.clone(),
                    color: Some("sky".into()),
                    note: Some("更新批注关键词BETA".into()),
                    tags: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.color, "sky");
        assert_eq!(updated.note, "更新批注关键词BETA");

        let fts_old_hits: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM highlights_fts WHERE highlights_fts MATCH 'alpha'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let fts_new_hits: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM highlights_fts WHERE highlights_fts MATCH 'beta'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_old_hits, 0);
        assert_eq!(fts_new_hits, 1);

        // First delete returns true; duplicate delete returns false (idempotent)
        assert!(db.delete_highlight(0, created.id.clone()).await.unwrap());
        assert!(!db.delete_highlight(0, created.id.clone()).await.unwrap());

        // Directly verify ZERO orphan FTS rows remain for hl_rowid and highlight_id
        let fts_orphan_rowid: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM highlights_fts WHERE rowid = ?1",
                params![hl_rowid],
                |r| r.get(0),
            )
            .unwrap();
        let fts_orphan_id: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM highlights_fts WHERE highlight_id = ?1",
                params![created.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_orphan_rowid, 0);
        assert_eq!(fts_orphan_id, 0);

        let all_after = db
            .list_highlights(HighlightListQuery {
                article_id: Some(article_id),
                color: None,
                search: None,
                limit: Some(50),
                offset: Some(0),
            })
            .await
            .unwrap();
        assert!(!all_after.items.iter().any(|h| h.id == created.id));
    }

    #[tokio::test]
    async fn v2_to_v3_migration_is_isolated_idempotent_and_rejects_future_versions() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("kuu.sqlite");

        // Build an authentic v2 database with user_version = 2 and a deliberate sentinel:
        // - updated_at > clipped_at with user_edited = 0 (must NOT be flipped to 1 by v1->v2 heuristic!)
        // - custom FTS token sentinel 'v2sentinel' (must NOT be wiped/rebuilt by v1->v2 rebuild!)
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE articles (
                    id TEXT PRIMARY KEY,
                    canonical_url TEXT NOT NULL UNIQUE,
                    original_url TEXT NOT NULL,
                    title TEXT NOT NULL,
                    author TEXT,
                    site_name TEXT,
                    published_at TEXT,
                    clipped_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    status TEXT NOT NULL DEFAULT 'inbox',
                    source_type TEXT NOT NULL DEFAULT 'clip',
                    excerpt TEXT NOT NULL DEFAULT '',
                    content_markdown TEXT NOT NULL,
                    content_html TEXT NOT NULL DEFAULT '',
                    word_count INTEGER NOT NULL DEFAULT 0,
                    reading_time_min INTEGER NOT NULL DEFAULT 1,
                    tags_json TEXT NOT NULL DEFAULT '[]',
                    lead_image_hash TEXT,
                    is_starred INTEGER NOT NULL DEFAULT 0,
                    scroll_progress REAL NOT NULL DEFAULT 0.0,
                    user_edited INTEGER NOT NULL DEFAULT 0,
                    is_stress INTEGER NOT NULL DEFAULT 0,
                    obsidian_article_path TEXT,
                    obsidian_notes_path TEXT,
                    obsidian_synced_at INTEGER
                );
                CREATE TABLE highlights (
                    id TEXT PRIMARY KEY,
                    article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
                    color TEXT NOT NULL DEFAULT 'amber',
                    quote TEXT NOT NULL,
                    prefix TEXT NOT NULL DEFAULT '',
                    suffix TEXT NOT NULL DEFAULT '',
                    paragraph_index INTEGER NOT NULL DEFAULT 0,
                    end_paragraph_index INTEGER NOT NULL DEFAULT 0,
                    start_offset INTEGER NOT NULL DEFAULT 0,
                    end_offset INTEGER NOT NULL DEFAULT 0,
                    note TEXT NOT NULL DEFAULT '',
                    tags_json TEXT NOT NULL DEFAULT '[]',
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE media_assets (
                    sha256 TEXT PRIMARY KEY,
                    original_url TEXT NOT NULL,
                    mime_type TEXT NOT NULL,
                    byte_size INTEGER NOT NULL,
                    width INTEGER NOT NULL DEFAULT 0,
                    height INTEGER NOT NULL DEFAULT 0,
                    original_rel_path TEXT NOT NULL,
                    preview_rel_path TEXT NOT NULL,
                    picgo_url TEXT,
                    picgo_uploaded_at INTEGER,
                    created_at INTEGER NOT NULL
                );
                CREATE TABLE article_media (
                    article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
                    original_url TEXT NOT NULL,
                    sha256 TEXT NOT NULL REFERENCES media_assets(sha256) ON DELETE CASCADE,
                    PRIMARY KEY (article_id, original_url)
                );
                CREATE TABLE settings (key TEXT PRIMARY KEY, value_json TEXT NOT NULL);
                CREATE VIRTUAL TABLE articles_fts USING fts5(
                    article_id UNINDEXED, title_tokens, excerpt_tokens, content_tokens, author_tokens, tokenize='unicode61'
                );
                CREATE VIRTUAL TABLE highlights_fts USING fts5(
                    highlight_id UNINDEXED, article_id UNINDEXED, quote_tokens, note_tokens, tokenize='unicode61'
                );
                INSERT INTO articles (id, canonical_url, original_url, title, clipped_at, updated_at, content_markdown, user_edited)
                VALUES ('v2-art', 'https://example.com/v2', 'https://example.com/v2', 'V2文章', 1000, 9999, '正文不变', 0);
                INSERT INTO articles_fts (rowid, article_id, title_tokens, excerpt_tokens, content_tokens, author_tokens)
                VALUES (1, 'v2-art', 'v2sentinel', '', '正文', '');
                PRAGMA user_version = 2;",
            )
            .unwrap();
        }

        // Open upgrades v2 -> v3 cleanly
        let db = Database::open(dir.path()).unwrap();
        {
            let check = Connection::open(&db_path).unwrap();
            let ver: i64 = check
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ver, 4);

            // v1->v2 heuristic MUST NOT have run!
            let user_edited: i64 = check
                .query_row("SELECT user_edited FROM articles WHERE id = 'v2-art'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(user_edited, 0, "v2->v3 must NEVER re-run v1->v2 user_edited heuristic");

            // Existing FTS row MUST NOT have been wiped/rebuilt!
            let fts_sentinel: i64 = check
                .query_row(
                    "SELECT COUNT(*) FROM articles_fts WHERE articles_fts MATCH 'v2sentinel'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(fts_sentinel, 1, "v2->v3 must NEVER rebuild existing v2 FTS rows");

            // content_revision defaulted to 1
            let rev: i64 = check
                .query_row("SELECT content_revision FROM articles WHERE id = 'v2-art'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rev, 1);
        }
        drop(db);

        // Re-opening v3 DB is idempotent
        let db2 = Database::open(dir.path()).unwrap();
        let art = db2.get_article("v2-art".into()).await.unwrap().unwrap();
        assert_eq!(art.summary.content_revision, 1);
        drop(db2);

        // Future version v99 MUST be refused!
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "user_version", 99_i64).unwrap();
        }
        let err = Database::open(dir.path()).err().expect("v99 must be rejected");
        assert!(err.contains("99"));

        // Foreign key violation in v2 DB MUST fail v3 migration cleanly
        let bad_dir = tempfile::tempdir().unwrap();
        let bad_db_path = bad_dir.path().join("kuu.sqlite");
        {
            let conn = Connection::open(&bad_db_path).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 CREATE TABLE articles (
                    id TEXT PRIMARY KEY, canonical_url TEXT NOT NULL UNIQUE, original_url TEXT NOT NULL,
                    title TEXT NOT NULL, author TEXT, site_name TEXT, published_at TEXT,
                    clipped_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                    status TEXT NOT NULL DEFAULT 'inbox', source_type TEXT NOT NULL DEFAULT 'clip',
                    excerpt TEXT NOT NULL DEFAULT '', content_markdown TEXT NOT NULL,
                    content_html TEXT NOT NULL DEFAULT '', word_count INTEGER NOT NULL DEFAULT 0,
                    reading_time_min INTEGER NOT NULL DEFAULT 1, tags_json TEXT NOT NULL DEFAULT '[]',
                    lead_image_hash TEXT, is_starred INTEGER NOT NULL DEFAULT 0,
                    scroll_progress REAL NOT NULL DEFAULT 0.0, user_edited INTEGER NOT NULL DEFAULT 0,
                    is_stress INTEGER NOT NULL DEFAULT 0, obsidian_article_path TEXT,
                    obsidian_notes_path TEXT, obsidian_synced_at INTEGER
                 );
                 CREATE TABLE highlights (
                    id TEXT PRIMARY KEY,
                    article_id TEXT NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
                    color TEXT NOT NULL DEFAULT 'amber', quote TEXT NOT NULL,
                    prefix TEXT NOT NULL DEFAULT '', suffix TEXT NOT NULL DEFAULT '',
                    paragraph_index INTEGER NOT NULL DEFAULT 0, end_paragraph_index INTEGER NOT NULL DEFAULT 0,
                    start_offset INTEGER NOT NULL DEFAULT 0, end_offset INTEGER NOT NULL DEFAULT 0,
                    note TEXT NOT NULL DEFAULT '', tags_json TEXT NOT NULL DEFAULT '[]',
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                 );
                 INSERT INTO highlights (id, article_id, quote, created_at, updated_at)
                 VALUES ('orphan-hl', 'missing-article', 'broken fk', 1000, 1000);
                 PRAGMA user_version = 2;",
            )
            .unwrap();
        }
        let fk_err = Database::open(bad_dir.path())
            .err()
            .expect("Broken FK must fail v3 migration");
        assert!(fk_err.contains("Foreign key"));
    }

    #[tokio::test]
    async fn rss_multi_feed_dedup_conflict_clip_protection_unsubscribe_and_6sql_filters() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let (feed_a, dup_a) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://a.example.com/rss.xml".into(),
                canonical_feed_url: "https://a.example.com/rss.xml".into(),
                site_url: Some("https://a.example.com".into()),
                title: "Feed A".into(),
                description: String::new(),
                folder: "Tech".into(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();
        assert!(!dup_a);

        let (feed_b, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://b.example.com/rss.xml".into(),
                canonical_feed_url: "https://b.example.com/rss.xml".into(),
                site_url: Some("https://b.example.com".into()),
                title: "Feed B".into(),
                description: String::new(),
                folder: "Tech".into(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();

        let now = Utc::now().timestamp_millis();

        // 1. Feed A inserts a fresh RSS article
        let out_a = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed_a.id.clone(),
                    guid: "guid-shared".into(),
                    original_url: "https://shared.example.com/post-1".into(),
                    canonical_url: "https://shared.example.com/post-1".into(),
                    title: "共享文章标题".into(),
                    author: Some("Alice".into()),
                    site_name: Some("Feed A".into()),
                    published_at: None,
                    excerpt: "摘要A".into(),
                    content_markdown: "共享文章初始正文，包含特异字：曌。".into(),
                    content_html: String::new(),
                    clipped_at: now - 2000,
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap();
        let shared_article_id = match out_a {
            RssUpsertOutcome::Inserted {
                article_id,
                content_revision,
            } => {
                assert_eq!(content_revision, 1);
                article_id
            }
            other => panic!("Expected Inserted, got {other:?}"),
        };

        // 2. Feed B ingests the SAME canonical URL -> links in feed_entries without modifying articles!
        let out_b = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed_b.id.clone(),
                    guid: "guid-from-b".into(),
                    original_url: "https://shared.example.com/post-1".into(),
                    canonical_url: "https://shared.example.com/post-1".into(),
                    title: "绝不可覆盖的标题B".into(),
                    author: Some("Bob".into()),
                    site_name: Some("Feed B".into()),
                    published_at: None,
                    excerpt: "覆盖摘要".into(),
                    content_markdown: "绝不可覆盖的正文B".into(),
                    content_html: String::new(),
                    clipped_at: now - 1000,
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            out_b,
            RssUpsertOutcome::LinkedExisting {
                article_id: shared_article_id.clone()
            }
        );

        let shared_detail = db.get_article(shared_article_id.clone()).await.unwrap().unwrap();
        assert_eq!(shared_detail.summary.title, "共享文章标题");
        assert!(shared_detail.content_markdown.contains("初始正文"));

        // 3. Existing clipped article MUST NOT be overwritten by RSS, but gets linked in feed_entries
        let clipped = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://clipped.example.com/deep-dive".into(),
                title: "用户手剪精读版".into(),
                author: Some("Tim".into()),
                site_name: Some("Clipped".into()),
                published_at: None,
                excerpt: None,
                content_markdown: "完整精读手剪正文，含关键词本地优先。".into(),
                content_html: None,
                tags: Some(vec!["精选".into()]),
                status: Some("library".into()),
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: None,
            })
            .await
            .unwrap();
        let clip_id = clipped.article.summary.id.clone();

        let rss_over_clip = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed_a.id.clone(),
                    guid: "guid-clip".into(),
                    original_url: "https://clipped.example.com/deep-dive".into(),
                    canonical_url: "https://clipped.example.com/deep-dive".into(),
                    title: "RSS 简短标题".into(),
                    author: None,
                    site_name: Some("Feed A".into()),
                    published_at: None,
                    excerpt: "RSS 摘要".into(),
                    content_markdown: "RSS 短摘要".into(),
                    content_html: String::new(),
                    clipped_at: now - 500,
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            rss_over_clip,
            RssUpsertOutcome::LinkedExisting {
                article_id: clip_id.clone()
            }
        );
        let clip_after = db.get_article(clip_id.clone()).await.unwrap().unwrap();
        assert_eq!(clip_after.summary.title, "用户手剪精读版");
        assert_eq!(clip_after.summary.status, "library");
        assert_eq!(clip_after.summary.source_type, "clip");
        assert_eq!(clip_after.summary.tags, vec!["精选".to_string()]);

        // 4. Dual-key conflict: Feed A reuses "guid-shared" (mapped to shared_article_id) with
        //    canonical_url of clip_id -> MUST skip conflict without mutating either!
        let conflict = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed_a.id.clone(),
                    guid: "guid-shared".into(),
                    original_url: "https://clipped.example.com/deep-dive".into(),
                    canonical_url: "https://clipped.example.com/deep-dive".into(),
                    title: "冲突条目".into(),
                    author: None,
                    site_name: None,
                    published_at: None,
                    excerpt: String::new(),
                    content_markdown: "冲突".into(),
                    content_html: String::new(),
                    clipped_at: now,
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(conflict, RssUpsertOutcome::SkippedConflict);

        // 5. Verify feed article_count & 6-SQL filters (feed_id, only_subscribed_feeds, source_type, exclude_stress)
        let feeds = db.list_feeds().await.unwrap();
        let fa = feeds.iter().find(|f| f.id == feed_a.id).unwrap();
        let fb = feeds.iter().find(|f| f.id == feed_b.id).unwrap();
        assert_eq!(fa.article_count, 2); // shared_article_id + clip_id
        assert_eq!(fb.article_count, 1); // shared_article_id

        // Filtering by feed_a shows BOTH the RSS article and the linked clipped article!
        let list_a = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(feed_a.id.clone()),
                exclude_stress: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(list_a.total_count, 2);
        assert!(list_a.items.iter().any(|a| a.id == clip_id));

        // Search inside feed_b for a word present ONLY in feed_a's clipped article ("本地优先")
        // returns 0, while single-char CJK LIKE fallback in feed_b ("曌") returns 1!
        let search_b_miss = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(feed_b.id.clone()),
                search: Some("本地优先".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(search_b_miss.total_count, 0);

        let search_b_like = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                feed_id: Some(feed_b.id.clone()),
                search: Some("曌".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(search_b_like.total_count, 1);
        assert_eq!(search_b_like.items[0].id, shared_article_id);

        // Create highlight on shared RSS article, then unsubscribe BOTH feeds -> article & highlight survive!
        let hl = db
            .create_highlight(
                0,
                CreateHighlightInput {
                    article_id: shared_article_id.clone(),
                    color: "amber".into(),
                    quote: "共享文章初始正文".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    paragraph_index: 0,
                    end_paragraph_index: Some(0),
                    start_offset: 0,
                    end_offset: 8,
                    note: Some("退订也要保留".into()),
                    tags: None,
                    expected_content_revision: Some(1),
                },
            )
            .await
            .unwrap();

        assert!(db.delete_feed(feed_a.id.clone()).await.unwrap());
        assert!(db.delete_feed(feed_b.id.clone()).await.unwrap());

        // Article & highlight MUST still exist!
        assert!(db.get_article(shared_article_id.clone()).await.unwrap().is_some());
        let hls = db
            .list_highlights(HighlightListQuery {
                article_id: Some(shared_article_id.clone()),
                color: None,
                search: None,
                limit: Some(10),
                offset: Some(0),
            })
            .await
            .unwrap();
        assert_eq!(hls.items.len(), 1);
        assert_eq!(hls.items[0].id, hl.id);

        // only_subscribed_feeds now returns 0, while source_type = "rss" still returns the unsubscribed RSS article!
        let sub_only = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                only_subscribed_feeds: Some(true),
                exclude_stress: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(sub_only.total_count, 0);

        let all_rss = db
            .list_articles(ArticleListQuery {
                status: Some("all".into()),
                source_type: Some("rss".into()),
                exclude_stress: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(all_rss.total_count, 1);
        assert_eq!(all_rss.items[0].id, shared_article_id);
    }

    #[tokio::test]
    async fn inline_upgrade_rollback_preserves_shared_sha_and_remote_cover() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://rev.example.com/rss.xml".into(),
                canonical_feed_url: "https://rev.example.com/rss.xml".into(),
                site_url: None,
                title: "Rev Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();

        let inserted = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed.id.clone(),
                    guid: "rev-1".into(),
                    original_url: "https://rev.example.com/post-1".into(),
                    canonical_url: "https://rev.example.com/post-1".into(),
                    title: "版本保护测试".into(),
                    author: None,
                    site_name: Some("Rev Feed".into()),
                    published_at: None,
                    excerpt: "短摘要".into(),
                    content_markdown: "这是一段简短的 RSS 摘要。".into(),
                    content_html: String::new(),
                    clipped_at: Utc::now().timestamp_millis(),
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap();
        let RssUpsertOutcome::Inserted { article_id, .. } = inserted else {
            panic!("expected insert");
        };

        use crate::media::{prepare_inline_image, sanitize_and_store_image, InlineBudget};

        let png = |size| {
            let mut out = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(image::RgbImage::new(size, 8))
                .write_to(&mut out, image::ImageFormat::Png)
                .unwrap();
            out.into_inner()
        };
        let shared =
            sanitize_and_store_image(db.media_root(), &png(8), "https://cdn.site/shared").unwrap();
        let shared_path = db.media_root().join(&shared.original_rel_path);
        let original = std::fs::read(&shared_path).unwrap();
        let candidates = || {
            let inline = [8, 1500].map(|size| {
                prepare_inline_image(&png(size), &mut InlineBudget::default()).unwrap()
            });
            let remote_urls = vec!["https://cdn.site/cover".to_string()];
            let mut ordered_urls = remote_urls.clone();
            ordered_urls.extend(inline.iter().map(|img| img.media.original_url.clone()));
            FullTextMedia {
                remote_urls,
                inline: inline.into(),
                ordered_urls,
            }
        };
        let images = candidates();
        let new_path = db
            .media_root()
            .join(&images.inline[1].media.original_rel_path);
        let preview = db
            .media_root()
            .join(&images.inline[1].media.preview_rel_path);
        let check = || {
            assert_eq!(std::fs::read(&shared_path).unwrap(), original);
            assert!(!new_path.exists() && !preview.exists());
            for folder in ["originals", "previews"] {
                let path = db.media_root().join(folder);
                if path.exists() {
                    assert!(std::fs::read_dir(path)
                        .unwrap()
                        .all(|p| p.unwrap().path() == shared_path));
                }
            }
        };
        let full = format!(
            "{} ![](<https://cdn.site/cover>) ![](<{}>) ![](<{}>)",
            "A complete body containing much more detail. ".repeat(20),
            images.inline[0].media.original_url,
            images.inline[1].media.original_url
        );
        let upgrade = |revision, markdown| {
            db.upgrade_full_text_with_candidates(
                0,
                None,
                article_id.clone(),
                revision,
                markdown,
                String::new(),
                None,
                candidates(),
                None,
            )
        };
        assert!(!upgrade(1, "short".into()).await.unwrap().upgraded);
        check();

        // Deterministically change the revision between snapshot and writer.
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let writer = db.clone();
        let id = article_id.clone();
        let md = full.clone();
        let task = tokio::spawn(async move {
            writer
                .upgrade_article_full_text_inner(
                    0,
                    None,
                    id,
                    1,
                    md,
                    String::new(),
                    None,
                    images,
                    None,
                    Some(PrecomputeBarrierHook {
                        entered_tx,
                        release_rx,
                    }),
                )
                .await
        });
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
            .await
            .unwrap();
        let id = article_id.clone();
        db.run_write(move |conn| {
            conn.execute("UPDATE articles SET content_revision=2 WHERE id=?1", [id])
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        release_tx.send(()).unwrap();
        assert!(!task.await.unwrap().unwrap().upgraded);
        check();

        // Hold the writer until the upgrade has staged its files and queued
        // the transaction. Dropping the requester must cancel publication.
        let (started, ready) = oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let blocker = db.clone();
        let blocked = tokio::spawn(async move {
            blocker
                .run_write(move |_| {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                    Ok(())
                })
                .await
                .unwrap();
        });
        ready.await.unwrap();
        let tx = db.inner.writer_tx.as_ref().unwrap();
        let before = tx.capacity();
        let writer = db.clone();
        let id = article_id.clone();
        let md = full.clone();
        let images = candidates();
        let queued = tokio::spawn(async move {
            writer
                .upgrade_full_text_with_candidates(
                    0,
                    None,
                    id,
                    2,
                    md,
                    String::new(),
                    None,
                    images,
                    None,
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while tx.capacity() == before {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        queued.abort();
        assert!(queued.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        blocked.await.unwrap();
        db.run_write(|_| Ok(())).await.unwrap();
        check();
        assert_eq!(
            db.get_article(article_id.clone())
                .await
                .unwrap()
                .unwrap()
                .summary.content_revision,
            2
        );

        // Deferred constraint fails at COMMIT, after original and preview publication.
        db.run_write(|conn| conn.execute_batch("
            CREATE TABLE rollback_test(id TEXT REFERENCES articles(id) DEFERRABLE INITIALLY DEFERRED);
            CREATE TRIGGER fail_upgrade AFTER UPDATE OF content_markdown ON articles
            BEGIN INSERT INTO rollback_test VALUES ('missing'); END;
        ").map_err(|e|e.to_string())).await.unwrap();
        let err = upgrade(2, full.clone()).await.err().unwrap();
        assert!(err.contains("Commit full-text upgrade failed"), "{err}");
        check();
        db.run_write(|conn| {
            conn.execute_batch("DROP TRIGGER fail_upgrade;")
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        let accepted = upgrade(2, full).await.unwrap();
        assert!(accepted.upgraded && new_path.exists() && preview.exists());
        assert!(accepted.article.summary.lead_image_hash.is_none());
        let mut cover = shared;
        cover.original_url = "https://cdn.site/cover".into();
        db.attach_media_to_article(article_id.clone(), 3, cover.clone())
            .await
            .unwrap();
        let article = db.get_article(article_id).await.unwrap().unwrap();
        assert_eq!(article.summary.lead_image_hash, Some(cover.sha256));
    }

    #[tokio::test]
    async fn content_revision_protects_highlights_fulltext_upgrade_media_and_startup_gc() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://rev.example.com/rss.xml".into(),
                canonical_feed_url: "https://rev.example.com/rss.xml".into(),
                site_url: None,
                title: "Rev Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();

        let inserted = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed.id.clone(),
                    guid: "rev-1".into(),
                    original_url: "https://rev.example.com/post-1".into(),
                    canonical_url: "https://rev.example.com/post-1".into(),
                    title: "版本保护测试".into(),
                    author: None,
                    site_name: Some("Rev Feed".into()),
                    published_at: None,
                    excerpt: "短摘要".into(),
                    content_markdown: "这是一段简短的 RSS 摘要。".into(),
                    content_html: String::new(),
                    clipped_at: Utc::now().timestamp_millis(),
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap();
        let RssUpsertOutcome::Inserted { article_id, .. } = inserted else {
            panic!("expected insert");
        };

        // Attach a cached image at revision 1
        let cached = generate_synthetic_stress_image(db.media_root(), 0).unwrap();
        let attached_ok = db
            .attach_media_to_article(article_id.clone(), 1, cached.clone())
            .await
            .unwrap();
        assert!(attached_ok);
        let media_resp = db.get_article_media(article_id.clone()).await.unwrap().unwrap();
        assert_eq!(media_resp.content_revision, 1);
        assert_eq!(media_resp.lead_image_hash.as_deref(), Some(cached.sha256.as_str()));
        assert_eq!(media_resp.media_map.len(), 1);

        // Stale revision in attach_media_to_article returns Ok(false)
        let stale_attach = db
            .attach_media_to_article(article_id.clone(), 99, cached.clone())
            .await
            .unwrap();
        assert!(!stale_attach);

        // Downgrade to shorter content is refused by upgrade_article_full_text
        let downgrade = db
            .upgrade_article_full_text(0, article_id.clone(), 1, "更短".into(), String::new(), None)
            .await
            .unwrap();
        assert!(!downgrade.upgraded);

        // Genuine full-text upgrade bumps content_revision 1 -> 2, clears old article_media & lead_image_hash,
        // and NEVER deletes the shared disk file at runtime!
        let long_body = "这是一篇完整的深度长文正文，用于验证从短摘要升级到完整正文的事务原子性。".repeat(8);
        let upgraded = db
            .upgrade_article_full_text(
                0,
                article_id.clone(),
                1,
                long_body.clone(),
                String::new(),
                None,
            )
            .await
            .unwrap();
        assert!(upgraded.upgraded);
        assert_eq!(upgraded.article.summary.content_revision, 2);
        assert!(upgraded.article.summary.lead_image_hash.is_none());
        assert!(upgraded.article.media_map.is_empty());
        // Disk file MUST still exist at runtime!
        assert!(db.media_root().join(&cached.original_rel_path).exists());

        // Highlight with stale expected_content_revision = 1 MUST be rejected!
        let stale_hl = db
            .create_highlight(
                0,
                CreateHighlightInput {
                    article_id: article_id.clone(),
                    color: "amber".into(),
                    quote: "完整".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    paragraph_index: 0,
                    end_paragraph_index: Some(0),
                    start_offset: 0,
                    end_offset: 2,
                    note: None,
                    tags: None,
                    expected_content_revision: Some(1),
                },
            )
            .await;
        assert!(stale_hl.is_err());

        // Highlight with matching expected_content_revision = 2 succeeds
        let ok_hl = db
            .create_highlight(
                0,
                CreateHighlightInput {
                    article_id: article_id.clone(),
                    color: "amber".into(),
                    quote: "深度长文".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    paragraph_index: 0,
                    end_paragraph_index: Some(0),
                    start_offset: 0,
                    end_offset: 4,
                    note: None,
                    tags: None,
                    expected_content_revision: Some(2),
                },
            )
            .await
            .unwrap();
        assert_eq!(ok_hl.article_id, article_id);

        // Now that article has a highlight, full-text upgrade MUST be refused!
        let blocked_ft = db
            .upgrade_article_full_text(
                0,
                article_id.clone(),
                2,
                format!("{long_body}{long_body}"),
                String::new(),
                None,
            )
            .await
            .unwrap();
        assert!(!blocked_ft.upgraded);

        // And duplicate clip WITHOUT force_overwrite MUST freeze content because highlight exists!
        let frozen_clip = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://rev.example.com/post-1".into(),
                title: "试图覆盖带高亮文章".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "不应覆写".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: Some(false),
            })
            .await
            .unwrap();
        assert!(frozen_clip.preserved_user_edits);
        assert_eq!(frozen_clip.article.summary.content_revision, 2);

        // A forced overwrite is rejected even for an existing article.
        let forced_clip = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://rev.example.com/post-1".into(),
                title: "强制剪存覆盖".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "新的手剪正文".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: Some(true),
            })
            .await
            .unwrap_err();
        assert!(forced_clip.contains("不能覆盖"));
        let original = db.get_article(frozen_clip.article.summary.id.clone()).await.unwrap().unwrap();
        assert_eq!(original.summary.content_revision, 2);
        assert_eq!(
            original.content_markdown,
            frozen_clip.article.content_markdown
        );
        let preview = db.delete_preview(original.summary.id, 0).await.unwrap();
        let deleted = db.delete_article(preview).await.unwrap();
        db.purge(vec![deleted], false).await.unwrap();

        // Startup GC on next Database::open MUST reclaim the orphaned disk file!
        let orig_path = db.media_root().join(&cached.original_rel_path);
        assert!(orig_path.exists());
        drop(db);

        let _reopened = Database::open(dir.path()).unwrap();
        assert!(
            !orig_path.exists(),
            "Startup GC must remove unreferenced SHA-256 disk files on Database::open"
        );
    }

    #[tokio::test]
    async fn dual_instance_open_skips_startup_disk_gc_while_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        // Instance A opens first -> acquires LOCK_EX, runs startup GC, atomically downgrades to LOCK_SH
        let db_a = Database::open(dir.path()).unwrap();

        // Instance B opens while A is running -> try_lock() fails, skips GC, acquires & holds LOCK_SH
        let db_b = Database::open(dir.path()).unwrap();

        // Instance A exits FIRST (releases A's LOCK_SH), while Instance B remains active!
        drop(db_a);

        // Instance B writes an uncommitted media file BEFORE its DB row is committed
        let uncommitted = generate_synthetic_stress_image(db_b.media_root(), 1).unwrap();
        let orig_path = db_b.media_root().join(&uncommitted.original_rel_path);
        assert!(orig_path.exists());

        // Instance C opens the SAME data_dir while B is still alive holding LOCK_SH:
        // C's try_lock() MUST fail and skip startup disk GC so B's uncommitted file is untouched!
        let db_c = Database::open(dir.path()).unwrap();
        assert!(
            orig_path.exists(),
            "Instance C must skip startup disk GC while Instance B holds shared runtime lock"
        );

        // Once BOTH B and C exit, zero lock holders remain -> Instance D acquires LOCK_EX and reclaims file!
        drop(db_c);
        drop(db_b);
        let _db_d = Database::open(dir.path()).unwrap();
        assert!(
            !orig_path.exists(),
            "Startup GC must reclaim unreferenced media file once all active instances exit"
        );
    }

    #[tokio::test]
    async fn database_open_fails_closed_when_process_lock_cannot_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        // Occupy `<data_dir>/.kuu.lock` with a directory so opening it as a lock file MUST fail
        std::fs::create_dir_all(dir.path().join(".kuu.lock")).unwrap();

        let opened = Database::open(dir.path());
        assert!(
            opened.is_err(),
            "Database::open must fail closed when .kuu.lock cannot be opened/locked"
        );
        assert!(
            !dir.path().join("kuu.sqlite").exists(),
            "No SQLite database may be created or written without holding .kuu.lock"
        );
    }

    #[tokio::test]
    async fn strip_markdown_and_fulltext_upgrade_are_linear_on_100k_unpaired_brackets_without_blocking_highlights() {
        // 1. 100,000 unpaired `[` / `(` characters MUST complete in O(n) linear time (well under 500ms!)
        let pathological = format!("{}有效可见正文补充说明{}", "[(".repeat(50_000), "内容".repeat(120));
        let started = Instant::now();
        let visible_len = effective_content_chars(&pathological);
        let elapsed = started.elapsed();
        assert!(visible_len >= 240);
        assert!(
            elapsed.as_millis() < 500,
            "strip_markdown_to_visible_text must be strictly O(n), took {}ms",
            elapsed.as_millis()
        );

        // 2. Deterministic barrier proof: pause `upgrade_article_full_text_inner` MID-PRECOMPUTATION
        // inside `spawn_blocking`, execute a concurrent `create_highlight` write on the single SQLite
        // writer thread, and prove it finishes BEFORE releasing the barrier!
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://perf.example.com/rss.xml".into(),
                canonical_feed_url: "https://perf.example.com/rss.xml".into(),
                site_url: None,
                title: "Perf Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();
        let RssUpsertOutcome::Inserted { article_id: rss_id, .. } = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed.id,
                    guid: "perf-1".into(),
                    original_url: "https://perf.example.com/p1".into(),
                    canonical_url: "https://perf.example.com/p1".into(),
                    title: "长文升级测试".into(),
                    author: None,
                    site_name: Some("Perf Feed".into()),
                    published_at: None,
                    excerpt: "短摘要".into(),
                    content_markdown: "简短摘要".into(),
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

        let other_clip = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://perf.example.com/other".into(),
                title: "另一篇阅读中的文章".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "正在阅读的另一篇文章正文，用于并发划词高亮测试。".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: None,
            })
            .await
            .unwrap();
        let other_id = other_clip.article.summary.id;

        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let db_u = db.clone();
        let db_h = db.clone();
        let upgrade_task = tokio::spawn(async move {
            db_u.upgrade_article_full_text_inner(
                0,
                None,
                rss_id,
                1,
                pathological,
                String::new(),
                None,
                FullTextMedia::default(),
                None,
                Some(PrecomputeBarrierHook {
                    entered_tx,
                    release_rx,
                }),
            )
            .await
        });

        // Wait deterministically until `spawn_blocking` precomputation is ACTIVE and paused at barrier
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("Upgrade precomputation must enter spawn_blocking barrier");
        })
        .await
        .unwrap();

        // While upgrade is STILL paused in precomputation, writer thread MUST remain completely free
        // and execute `create_highlight` immediately without timing out!
        let hl_started = Instant::now();
        let hl_res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            db_h.create_highlight(
                0,
                CreateHighlightInput {
                    article_id: other_id,
                    color: "amber".into(),
                    quote: "并发划词高亮测试".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    paragraph_index: 0,
                    end_paragraph_index: Some(0),
                    start_offset: 0,
                    end_offset: 8,
                    note: None,
                    tags: None,
                    expected_content_revision: Some(1),
                },
            ),
        )
        .await
        .expect("Writer thread MUST NOT be blocked while full-text upgrade precomputes")
        .unwrap();
        let hl_elapsed = hl_started.elapsed();
        assert_eq!(hl_res.quote, "并发划词高亮测试");
        assert!(
            hl_elapsed.as_millis() < 500,
            "Concurrent highlight write should complete immediately while upgrade precomputes (took {}ms)",
            hl_elapsed.as_millis()
        );

        // Now release the barrier and verify the full-text upgrade commits cleanly!
        release_tx.send(()).unwrap();
        let upgrade_res = upgrade_task.await.unwrap().unwrap();
        assert!(upgrade_res.upgraded);
        assert_eq!(upgrade_res.article.summary.content_revision, 2);
    }

    #[test]
    fn visible_content_anti_downgrade_rejects_pure_images_long_links_and_shortened_text() {
        let old_summary = "这是一篇关于本地优先阅读器架构设计与 SQLite WAL 写入队列优化的技术文章摘要，详细讨论了读写分离策略。";

        // 1. Pure image with huge 1500-char URL MUST be rejected
        let giant_img = format!(
            "![cover](<https://cdn.example.com/img/{}.jpg>)",
            "a".repeat(1500)
        );
        assert_eq!(effective_content_chars(&giant_img), 0);
        assert!(!is_significantly_richer_content(old_summary, &giant_img));

        // 2. Link with huge tracking URL but tiny visible label MUST be rejected
        let giant_link = format!(
            "[点击阅读原文](https://tracker.example.com/r?payload={})",
            "x".repeat(1500)
        );
        assert_eq!(effective_content_chars(&giant_link), 6);
        assert!(!is_significantly_richer_content(old_summary, &giant_link));

        // 3. Shorter visible prose padded with images & bare URLs MUST be rejected
        let shorter_with_noise = format!(
            "简短提示：请登录查看。\n\n![](<https://cdn.example.com/{}.png>)\n\nhttps://example.com/{}",
            "b".repeat(800),
            "c".repeat(800)
        );
        assert!(!is_significantly_richer_content(
            old_summary,
            &shorter_with_noise
        ));

        // 4. Genuine richer visible full-text MUST be accepted
        let full_text = format!(
            "{old_summary}\n\n{}\n\n{}",
            "在桌面端应用里，单写队列能够彻底避免 SQLITE_BUSY 锁冲突，同时通过只读连接池保障列表滚动与全文检索的极低尾延迟。",
            "进一步地，配合内容版本号机制与启动期排他锁垃圾回收，后台抓取任务不会破坏前台用户的划词高亮与正在编辑的批注草稿。"
        );
        assert!(is_significantly_richer_content(old_summary, &full_text));

        // 5. P2-2 dual-side Rust/TS parity counterexample: Chinese punctuation does NOT count as words!
        let old_punct = "摘要";
        let new_punct = format!("摘要{}", "甲，乙。".repeat(6));
        let (old_words, _) = estimate_reading_stats(&strip_markdown_to_visible_text(old_punct));
        let (new_words, _) = estimate_reading_stats(&strip_markdown_to_visible_text(&new_punct));
        assert_eq!(old_words, 2);
        assert_eq!(new_words, 14);
        assert_eq!(effective_content_chars(&new_punct), 26);
        assert!(
            !is_significantly_richer_content(old_punct, &new_punct),
            "Punctuation-padded short text (old=2 words, new=14 words, 26 visible chars) must be rejected"
        );
    }

    #[tokio::test]
    async fn reclip_keeps_first_revision_and_media_with_or_without_highlights() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let first = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://clipmedia.example.com/post".into(),
                title: "初版剪存".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "第一版正文，附带旧配图。".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: None,
            })
            .await
            .unwrap();
        let art_id = first.article.summary.id.clone();

        let img1 = generate_synthetic_stress_image(db.media_root(), 2).unwrap();
        assert!(db
            .attach_media_to_article(art_id.clone(), 1, img1.clone())
            .await
            .unwrap());
        let before = db.get_article_media(art_id.clone()).await.unwrap().unwrap();
        assert_eq!(before.media_map.len(), 1);
        assert_eq!(before.lead_image_hash.as_deref(), Some(img1.sha256.as_str()));

        // Re-clip overwriting content (no user edits, no highlights): MUST clear article_media & lead_image_hash
        // and prune orphan media_assets DB rows WITHOUT deleting disk files at runtime!
        let overwritten = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://clipmedia.example.com/post".into(),
                title: "第二版剪存".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "全新的第二版正文，不再包含旧配图。".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: None,
            })
            .await
            .unwrap();
        assert!(overwritten.preserved_user_edits);
        assert_eq!(overwritten.article.summary.content_revision, 1);
        assert!(overwritten.article.summary.lead_image_hash.is_some());
        assert_eq!(overwritten.article.media_map.len(), 1);
        assert_eq!(overwritten.article.content_markdown, first.article.content_markdown);
        assert!(db.media_root().join(&img1.original_rel_path).exists());

        let _hl = db
            .create_highlight(
                0,
                CreateHighlightInput {
                    article_id: art_id.clone(),
                    color: "amber".into(),
                    quote: "第一版正文".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    paragraph_index: 0,
                    end_paragraph_index: Some(0),
                    start_offset: 0,
                    end_offset: 5,
                    note: None,
                    tags: None,
                    expected_content_revision: Some(1),
                },
            )
            .await
            .unwrap();

        let frozen = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://clipmedia.example.com/post".into(),
                title: "被冻结的第三版".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "不应覆盖的正文".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: Some(false),
            })
            .await
            .unwrap();
        assert!(frozen.preserved_user_edits);
        assert_eq!(frozen.article.summary.content_revision, 1);
        assert_eq!(
            frozen.article.summary.lead_image_hash.as_deref(),
            Some(img1.sha256.as_str())
        );
        assert_eq!(frozen.article.media_map.len(), 1);
    }

    #[tokio::test]
    async fn auto_fulltext_rechecks_feed_state_while_manual_works_after_unsubscribe_and_stats_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let (feed_a, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://auto-a.example.com/rss.xml".into(),
                canonical_feed_url: "https://auto-a.example.com/rss.xml".into(),
                site_url: None,
                title: "Auto Feed A".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: true,
            })
            .await
            .unwrap();
        let (feed_b, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://auto-b.example.com/rss.xml".into(),
                canonical_feed_url: "https://auto-b.example.com/rss.xml".into(),
                site_url: None,
                title: "Auto Feed B".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();

        let now = Utc::now().timestamp_millis();
        let RssUpsertOutcome::Inserted { article_id, .. } = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed_a.id.clone(),
                    guid: "g-auto-1".into(),
                    original_url: "https://auto.example.com/article-1".into(),
                    canonical_url: "https://auto.example.com/article-1".into(),
                    title: "自动全文校验".into(),
                    author: None,
                    site_name: Some("Auto Feed A".into()),
                    published_at: None,
                    excerpt: "短摘要".into(),
                    content_markdown: "简短摘要。".into(),
                    content_html: String::new(),
                    clipped_at: now,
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

        // Link same article in feed_b as well -> get_rss_stats must deduplicate to 1!
        let _ = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed_b.id.clone(),
                    guid: "g-auto-1-b".into(),
                    original_url: "https://auto.example.com/article-1".into(),
                    canonical_url: "https://auto.example.com/article-1".into(),
                    title: "自动全文校验".into(),
                    author: None,
                    site_name: Some("Auto Feed B".into()),
                    published_at: None,
                    excerpt: "短摘要".into(),
                    content_markdown: "简短摘要。".into(),
                    content_html: String::new(),
                    clipped_at: now,
                    pending_image_urls: Vec::new(),
                    referrer_url: None,
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap();

        let stats = db.get_rss_stats().await.unwrap();
        assert_eq!(stats.total_subscribed_articles, 1);
        assert_eq!(stats.total_rss_articles, 1);

        let full_body = "这是一篇非常完整的技术全文内容，详细阐述了分布式本地优先存储与事务一致性的关键实现细节，确保用户在离线与在线切换之间获得无损的阅读体验。".repeat(3);

        // 1. Disabling fetch_full_text on feed_a blocks upgrade_article_full_text_auto!
        let _ = db
            .update_feed(
                feed_a.id.clone(),
                UpdateFeedPatch {
                    fetch_full_text: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let blocked_off = db
            .upgrade_article_full_text_auto(
                0,
                feed_a.id.clone(),
                article_id.clone(),
                1,
                full_body.clone(),
                String::new(),
                None,
            )
            .await
            .unwrap();
        assert!(!blocked_off.upgraded);

        // 2. Re-enable fetch_full_text, disable enabled -> still blocked!
        let _ = db
            .update_feed(
                feed_a.id.clone(),
                UpdateFeedPatch {
                    fetch_full_text: Some(true),
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let blocked_disabled = db
            .upgrade_article_full_text_auto(
                0,
                feed_a.id.clone(),
                article_id.clone(),
                1,
                full_body.clone(),
                String::new(),
                None,
            )
            .await
            .unwrap();
        assert!(!blocked_disabled.upgraded);

        // 3. Unsubscribe feed_a -> auto upgrade MUST be blocked, while MANUAL upgrade MUST still succeed!
        let _ = db.delete_feed(feed_a.id.clone()).await.unwrap();
        let blocked_unsub = db
            .upgrade_article_full_text_auto(
                0,
                feed_a.id.clone(),
                article_id.clone(),
                1,
                full_body.clone(),
                String::new(),
                None,
            )
            .await
            .unwrap();
        assert!(!blocked_unsub.upgraded);

        // Unsubscribe feed_b too so article is completely unsubscribed
        let _ = db.delete_feed(feed_b.id.clone()).await.unwrap();
        let stats_after = db.get_rss_stats().await.unwrap();
        assert_eq!(stats_after.total_subscribed_articles, 0);
        assert_eq!(stats_after.total_rss_articles, 1);

        // Manual upgrade STILL works on the unsubscribed RSS article!
        let manual_ok = db
            .upgrade_article_full_text(0, article_id.clone(), 1, full_body, String::new(), None)
            .await
            .unwrap();
        assert!(manual_ok.upgraded);
        assert_eq!(manual_ok.article.summary.content_revision, 2);
    }

    #[tokio::test]
    async fn upsert_clip_seeds_pending_media_atomically_and_preserves_on_highlight_freeze() {
        use crate::models::ClipImageCandidate;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();

        let (feed, _) = db
            .create_feed(NewFeedRecord {
                id: None,
                url: "https://clip-pending.example.com/rss.xml".into(),
                canonical_feed_url: "https://clip-pending.example.com/rss.xml".into(),
                site_url: None,
                title: "Clip Pending Feed".into(),
                description: String::new(),
                folder: String::new(),
                fetch_interval_min: 30,
                fetch_full_text: false,
            })
            .await
            .unwrap();

        let old_rss_img = "https://cdn.example.com/old-rss-img.png".to_string();
        let new_clip_img = "https://cdn.example.com/new-clip-img.png".to_string();
        let blocked_clip_img = "https://cdn.example.com/frozen-should-not-write.png".to_string();

        // 1. Insert RSS article with rev-1 pending image atomically inside `upsert_rss_item`
        let RssUpsertOutcome::Inserted { article_id, .. } = db
            .upsert_rss_item(
                RssIngestArticle {
                    feed_id: feed.id.clone(),
                    guid: "cp-1".into(),
                    original_url: "https://clip-pending.example.com/post-1".into(),
                    canonical_url: "https://clip-pending.example.com/post-1".into(),
                    title: "RSS 原文".into(),
                    author: None,
                    site_name: Some("Clip Pending Feed".into()),
                    published_at: None,
                    excerpt: "摘要".into(),
                    content_markdown: format!("![](<{old_rss_img}>)\n\nRSS 摘要正文"),
                    content_html: String::new(),
                    clipped_at: Utc::now().timestamp_millis(),
                    pending_image_urls: vec![old_rss_img.clone()],
                    referrer_url: Some("https://clip-pending.example.com/post-1".into()),
                    initial_pending_retry_at: 0,
                },
                false,
            )
            .await
            .unwrap()
        else {
            panic!("expected insert");
        };

        let pending_rev1 = db
            .list_pending_media_for_backfill(
                Some(feed.id.clone()),
                true,
                Utc::now().timestamp_millis(),
                20,
            )
            .await
            .unwrap();
        assert_eq!(pending_rev1.len(), 1);
        assert_eq!(pending_rev1[0].content_revision, 1);
        assert_eq!(pending_rev1[0].original_url, old_rss_img);

        let overwritten = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://clip-pending.example.com/post-1".into(),
                title: "重剪存精读版".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: format!("![](<{new_clip_img}>)\n\n重剪存后的完整精读正文。"),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: Some(vec![
                    ClipImageCandidate {
                        original_url: new_clip_img.clone(),
                        alt: None,
                        width: None,
                        height: None,
                    },
                    ClipImageCandidate {
                        original_url: new_clip_img.clone(),
                        alt: None,
                        width: None,
                        height: None,
                    },
                    ClipImageCandidate {
                        original_url: "javascript:alert(1)".into(),
                        alt: None,
                        width: None,
                        height: None,
                    },
                ]),
                force_overwrite: Some(false),
            })
            .await
            .unwrap();
        assert!(overwritten.preserved_user_edits);
        assert_eq!(overwritten.article.summary.content_revision, 1);

        assert_eq!(overwritten.article.summary.source_type, "rss");
        assert_eq!(overwritten.queue_urls, vec![old_rss_img.clone()]);
        let pending_again = db
            .list_pending_media_for_backfill(
                Some(feed.id.clone()),
                true,
                Utc::now().timestamp_millis(),
                20,
            )
            .await
            .unwrap();
        assert_eq!(pending_again.len(), 1);
        assert_eq!(pending_again[0].article_id, article_id);
        assert_eq!(pending_again[0].content_revision, 1);
        assert_eq!(pending_again[0].original_url, old_rss_img);

        let _hl = db
            .create_highlight(
                0,
                CreateHighlightInput {
                    article_id: article_id.clone(),
                    color: "amber".into(),
                    quote: "RSS 摘要正文".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    paragraph_index: 0,
                    end_paragraph_index: Some(0),
                    start_offset: 0,
                    end_offset: 8,
                    note: None,
                    tags: None,
                    expected_content_revision: Some(1),
                },
            )
            .await
            .unwrap();

        let frozen = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://clip-pending.example.com/post-1".into(),
                title: "不应覆写".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: format!("![](<{blocked_clip_img}>)\n\n冻结正文"),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: Some(vec![ClipImageCandidate {
                    original_url: blocked_clip_img,
                    alt: None,
                    width: None,
                    height: None,
                }]),
                force_overwrite: Some(false),
            })
            .await
            .unwrap();
        assert!(frozen.preserved_user_edits);
        assert_eq!(frozen.article.summary.content_revision, 1);

        let pending_after_freeze = db
            .list_pending_media_for_backfill(
                Some(feed.id),
                true,
                Utc::now().timestamp_millis(),
                20,
            )
            .await
            .unwrap();
        assert_eq!(pending_after_freeze.len(), 1);
        assert_eq!(pending_after_freeze[0].content_revision, 1);
        assert_eq!(pending_after_freeze[0].original_url, old_rss_img);

        // 4. P2-1: Clip with 45 distinct valid images persists ALL 45 (up to MAX_CLIP_IMAGES_PER_ARTICLE=60, NOT 30!)
        let forty_five_imgs: Vec<ClipImageCandidate> = (0..45)
            .map(|i| ClipImageCandidate {
                original_url: format!("https://cdn.example.com/clip-45/{i:02}.png"),
                alt: None,
                width: None,
                height: None,
            })
            .collect();
        let big_clip = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://clip-pending.example.com/post-45-imgs".into(),
                title: "四十五图剪存".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "包含四十五张长文插图的剪存正文。".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: Some(forty_five_imgs),
                force_overwrite: None,
            })
            .await
            .unwrap();
        let raw_conn = Connection::open(dir.path().join("kuu.sqlite")).unwrap();
        let persisted_count: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM article_pending_media WHERE article_id = ?1 AND content_revision = 1",
                params![big_clip.article.summary.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            persisted_count, 45,
            "Clip persistence cap must match MAX_CLIP_IMAGES_PER_ARTICLE (60), persisting all 45 images"
        );
    }

    #[tokio::test]
    async fn create_highlight_rejects_overlapping_ranges_and_allows_adjacent() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let clip = db
            .upsert_clip(ClipOrigin::Browser, ClipPayload {
                url: "https://example.com/overlap-guard".into(),
                title: "重叠高亮拦截测试".into(),
                author: None,
                site_name: None,
                published_at: None,
                excerpt: None,
                content_markdown: "第一段测试正文用于验证非重叠高亮区间。\n\n第二段正文验证跨段区间边界。".into(),
                content_html: None,
                tags: None,
                status: None,
                source_type: Some("clip".into()),
                images: None,
                force_overwrite: None,
            })
            .await
            .unwrap();
        let art_id = clip.article.summary.id;

        // 1. Create [0:4, 0:10)
        let first = db
            .create_highlight(
                0,
                CreateHighlightInput {
                    article_id: art_id.clone(),
                    color: "amber".into(),
                    quote: "测试正文用于".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    paragraph_index: 0,
                    end_paragraph_index: Some(0),
                    start_offset: 4,
                    end_offset: 10,
                    note: None,
                    tags: None,
                    expected_content_revision: Some(1),
                },
            )
            .await
            .unwrap();
        assert_eq!(first.start_offset, 4);

        // 2. Exact, nested, partial-left, partial-right, and cross-paragraph overlaps MUST be rejected
        for (sp, so, ep, eo) in [
            (0, 4, 0, 10),
            (0, 5, 0, 8),
            (0, 0, 0, 5),
            (0, 9, 0, 14),
            (0, 8, 1, 5),
        ] {
            let err = db
                .create_highlight(
                    0,
                    CreateHighlightInput {
                        article_id: art_id.clone(),
                        color: "sky".into(),
                        quote: "重叠片段".into(),
                        prefix: String::new(),
                        suffix: String::new(),
                        paragraph_index: sp,
                        end_paragraph_index: Some(ep),
                        start_offset: so,
                        end_offset: eo,
                        note: None,
                        tags: None,
                        expected_content_revision: Some(1),
                    },
                )
                .await
                .expect_err(&format!("Expected overlap ({sp}:{so}..{ep}:{eo}) to fail"));
            assert!(err.contains("重叠"), "Unexpected error: {err}");
        }

        // 3. Inverted or negative end_paragraph_index MUST be rejected (P2-7)
        let bad_end = db
            .create_highlight(
                0,
                CreateHighlightInput {
                    article_id: art_id.clone(),
                    color: "amber".into(),
                    quote: "倒序段落".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    paragraph_index: 2,
                    end_paragraph_index: Some(-1),
                    start_offset: 1,
                    end_offset: 3,
                    note: None,
                    tags: None,
                    expected_content_revision: Some(1),
                },
            )
            .await
            .expect_err("Inverted/negative end_paragraph_index must be rejected");
        assert!(bad_end.contains("无效"), "Unexpected error: {bad_end}");

        // 4. Adjacent non-overlapping intervals [0:0, 0:4) and [0:10, 0:16) MUST succeed
        db.create_highlight(
            0,
            CreateHighlightInput {
                article_id: art_id.clone(),
                color: "sage".into(),
                quote: "第一段测".into(),
                prefix: String::new(),
                suffix: String::new(),
                paragraph_index: 0,
                end_paragraph_index: Some(0),
                start_offset: 0,
                end_offset: 4,
                note: None,
                tags: None,
                expected_content_revision: Some(1),
            },
        )
        .await
        .unwrap();

        db.create_highlight(
            0,
            CreateHighlightInput {
                article_id: art_id,
                color: "rose".into(),
                quote: "验证非重叠高".into(),
                prefix: String::new(),
                suffix: String::new(),
                paragraph_index: 0,
                end_paragraph_index: Some(0),
                start_offset: 10,
                end_offset: 16,
                note: None,
                tags: None,
                expected_content_revision: Some(1),
            },
        )
        .await
        .unwrap();
    }
}
