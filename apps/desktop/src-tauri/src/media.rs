use crate::db::{Database, MediaDownloadEligibility};
use crate::models::{ArticleEventPayload, EVENT_ARTICLE_MEDIA_READY};
use image::{DynamicImage, GenericImageView, ImageFormat};
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, REFERER,
    USER_AGENT,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc as tokio_mpsc, Notify, Semaphore};
use url::{Host, Url};

pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024; // 5 MiB strict cap
pub const MAX_HTTP_BODY_BYTES: usize = 5 * 1024 * 1024; // 5 MiB strict decompressed cap
pub const MAX_FULLTEXT_RAW_HTML_BYTES: usize = 8 * 1024 * 1024; // 8 MiB raw full-text HTML cap (pre inline-image strip)
pub const KUU_INLINE_MEDIA_HOST: &str = "kuu-inline.invalid";
pub const MAX_URL_BYTES: usize = 2048;
pub const MAX_IMAGES_PER_ARTICLE: usize = 30;
pub const MAX_CLIP_IMAGES_PER_ARTICLE: usize = 60;
pub const MAX_IMAGE_DIMENSION: u32 = 8_192;
pub const MAX_IMAGE_PIXELS: u64 = 25_000_000; // ~25 MP (~75 MiB RGB8 decode budget)
pub const PREVIEW_MAX_WIDTH: u32 = 1_400;
pub const PREVIEW_MAX_HEIGHT: u32 = 2_800;
const MAX_REDIRECTS: usize = 5;
const TOTAL_FETCH_TIMEOUT: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const CLIP_QUEUE_CAPACITY: usize = 64;
const RSS_QUEUE_CAPACITY: usize = 256;
const GLOBAL_MEDIA_CONCURRENCY: usize = 4;

#[derive(Debug, Clone)]
pub struct CachedMedia {
    pub sha256: String,
    pub original_url: String,
    pub mime_type: String,
    pub byte_size: i64,
    pub width: u32,
    pub height: u32,
    pub original_rel_path: String,
    pub preview_rel_path: String,
}

#[derive(Debug, Clone)]
pub struct SafeHttpOptions {
    pub accept: Option<&'static str>,
    pub if_none_match: Option<String>,
    pub if_modified_since: Option<String>,
    /// URL that originally issued `if_none_match` / `if_modified_since`.
    /// Conditional headers are sent ONLY on hops matching this URL (or the initial URL if `None`).
    pub conditional_target_url: Option<String>,
    pub max_bytes: usize,
    pub send_cdn_referer: bool,
}

impl Default for SafeHttpOptions {
    fn default() -> Self {
        Self {
            accept: None,
            if_none_match: None,
            if_modified_since: None,
            conditional_target_url: None,
            max_bytes: MAX_HTTP_BODY_BYTES,
            send_cdn_referer: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SafeHttpResponse {
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Ok {
        final_url: String,
        content_type: Option<String>,
        etag: Option<String>,
        last_modified: Option<String>,
        bytes: Vec<u8>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    Enqueued,
    AlreadyInFlight,
    BudgetExhausted,
    QueueFull,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnqueueOutcome {
    pub result: EnqueueResult,
    pub enqueued_count: usize,
    pub has_more_not_in_flight: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaJobKind {
    Manual,
    ManualRetry,
    ManualFeed { feed_id: String },
    AutoRss { feed_id: Option<String> },
}

#[derive(Debug, Clone)]
pub struct ImageJob {
    pub article_id: String,
    pub expected_content_revision: i64,
    pub expected_trash_generation: i64,
    pub urls: Vec<String>,
    pub kind: MediaJobKind,
}

type InFlightKey = (String, i64, i64, String);

/// Shared URL sanitization, deduplication, and capping for image candidates
/// (clip cap = 60, RSS cap = 30) so immediate download queues and `article_pending_media`
/// always operate on the exact same validated URL list.
pub fn is_kuu_inline_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        // Malformed ports/authorities must not downgrade reserved sources to remote.
        return raw_url.to_ascii_lowercase().contains(KUU_INLINE_MEDIA_HOST);
    };
    parsed
        .host_str()
        .map(|h| {
            h.trim_end_matches('.')
                .eq_ignore_ascii_case(KUU_INLINE_MEDIA_HOST)
        })
        .unwrap_or_else(|| raw_url.to_ascii_lowercase().contains(KUU_INLINE_MEDIA_HOST))
}

/// Shared by candidate intake and persisted media verification. Preserve the
/// original key: URL parsing encodes spaces in legacy paths and queries for
/// transport only. Reject controls and ambiguous authorities before parsing.
pub(crate) fn is_remote_image_candidate(raw: &str) -> bool {
    if raw.len() > MAX_URL_BYTES || raw.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || rest.starts_with(['/', '\\'])
    {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    !crate::url_norm::is_internal_source(&parsed)
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.host_str().is_some_and(|host| {
            let host = host.trim_end_matches('.');
            host != "invalid" && !host.ends_with(".invalid")
        })
}

pub fn sanitize_image_candidate_urls(urls: &[String], max_count: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in urls {
        if out.len() >= max_count {
            break;
        }
        let trimmed = raw.trim();
        if is_remote_image_candidate(trimmed) && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

struct InFlightJobGuard {
    in_flight: Arc<Mutex<HashSet<InFlightKey>>>,
    active_jobs: Arc<AtomicUsize>,
    idle_notify: Arc<Notify>,
    article_id: String,
    expected_content_revision: i64,
    expected_trash_generation: i64,
    remaining_urls: Vec<String>,
}

impl InFlightJobGuard {
    fn release_url(&mut self, url: &str) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&(
                self.article_id.clone(),
                self.expected_content_revision,
                self.expected_trash_generation,
                url.to_string(),
            ));
        }
        if let Some(pos) = self.remaining_urls.iter().position(|u| u == url) {
            self.remaining_urls.swap_remove(pos);
        }
    }
}

impl Drop for InFlightJobGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.in_flight.lock() {
            for url in self.remaining_urls.drain(..) {
                guard.remove(&(
                    self.article_id.clone(),
                    self.expected_content_revision,
                    self.expected_trash_generation,
                    url,
                ));
            }
        }
        if self.active_jobs.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.idle_notify.notify_waiters();
        }
    }
}

pub(crate) struct InternalImageJob {
    pub(crate) job: ImageJob,
    guard: InFlightJobGuard,
}

/// Application-level dual-priority media cache worker pool shared by foreground clip ingest
/// and background RSS ingestion. Foreground clips strictly preempt background RSS via `biased;`,
/// and a global `in_flight` set prevents duplicate queueing/downloading of the same
/// `(article_id, expected_content_revision, original_url)` across refreshes and backfills.
#[derive(Clone)]
pub struct MediaCacheQueue {
    clip_tx: tokio_mpsc::Sender<InternalImageJob>,
    rss_tx: tokio_mpsc::Sender<InternalImageJob>,
    in_flight: Arc<Mutex<HashSet<InFlightKey>>>,
    active_jobs: Arc<AtomicUsize>,
    idle_notify: Arc<Notify>,
}

type MediaReady = Arc<dyn Fn(&str, i64) + Send + Sync>;

fn media_notifier(app: Option<AppHandle>) -> MediaReady {
    Arc::new(move |id, trash_generation| {
        if let Some(handle) = &app {
            let _ = handle.emit(
                EVENT_ARTICLE_MEDIA_READY,
                ArticleEventPayload {
                    trash_generation,
                    article_id: id.to_owned(),
                },
            );
        }
    })
}

impl MediaCacheQueue {
    pub fn new(db: Database, app_handle: Option<AppHandle>) -> Self {
        Self::spawn_inner(db, media_notifier(app_handle), false)
    }

    #[cfg(test)]
    pub(crate) fn new_allow_loopback_for_test(db: Database, app_handle: Option<AppHandle>) -> Self {
        Self::spawn_inner(db, media_notifier(app_handle), true)
    }

    #[cfg(test)]
    pub(crate) fn notifying_queue_for_test(db: Database, notify: MediaReady) -> Self {
        Self::spawn_inner(db, notify, true)
    }

    fn spawn_inner(db: Database, notify: MediaReady, allow_loopback_for_test: bool) -> Self {
        let (clip_tx, mut clip_rx) = tokio_mpsc::channel::<InternalImageJob>(CLIP_QUEUE_CAPACITY);
        let (rss_tx, mut rss_rx) = tokio_mpsc::channel::<InternalImageJob>(RSS_QUEUE_CAPACITY);
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let active_jobs = Arc::new(AtomicUsize::new(0));
        let idle_notify = Arc::new(Notify::new());
        let concurrency_sem = Arc::new(Semaphore::new(GLOBAL_MEDIA_CONCURRENCY));

        tokio::spawn(async move {
            let mut clip_open = true;
            let mut rss_open = true;

            while clip_open || rss_open {
                let Ok(permit) = concurrency_sem.clone().acquire_owned().await else {
                    break;
                };

                let internal_job = tokio::select! {
                    biased;
                    res = clip_rx.recv(), if clip_open => match res {
                        Some(j) => j,
                        None => {
                            clip_open = false;
                            drop(permit);
                            continue;
                        }
                    },
                    res = rss_rx.recv(), if rss_open => match res {
                        Some(j) => j,
                        None => {
                            rss_open = false;
                            drop(permit);
                            continue;
                        }
                    },
                };

                let db_clone = db.clone();
                let notify = notify.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    process_image_job(db_clone, notify, internal_job, allow_loopback_for_test)
                        .await;
                });
            }
        });

        Self {
            clip_tx,
            rss_tx,
            in_flight,
            active_jobs,
            idle_notify,
        }
    }

    fn enqueue_on_channel_budgeted(
        &self,
        tx: &tokio_mpsc::Sender<InternalImageJob>,
        job: ImageJob,
        max_count: usize,
    ) -> EnqueueOutcome {
        if job.urls.is_empty() {
            return EnqueueOutcome {
                result: EnqueueResult::AlreadyInFlight,
                enqueued_count: 0,
                has_more_not_in_flight: false,
            };
        }

        let mut newly_reserved = Vec::with_capacity(job.urls.len().min(max_count));
        let mut has_more_not_in_flight = false;
        let mut seen_in_call = HashSet::new();
        {
            let Ok(mut set) = self.in_flight.lock() else {
                return EnqueueOutcome {
                    result: EnqueueResult::Closed,
                    enqueued_count: 0,
                    has_more_not_in_flight: true,
                };
            };
            for url in job.urls {
                if !is_remote_image_candidate(&url) || !seen_in_call.insert(url.clone()) {
                    continue;
                }
                let key = (
                    job.article_id.clone(),
                    job.expected_content_revision,
                    job.expected_trash_generation,
                    url.clone(),
                );
                if set.contains(&key) {
                    continue;
                }
                if newly_reserved.len() < max_count {
                    set.insert(key);
                    newly_reserved.push(url);
                } else {
                    has_more_not_in_flight = true;
                    break;
                }
            }
        }

        if newly_reserved.is_empty() {
            return EnqueueOutcome {
                result: if has_more_not_in_flight {
                    EnqueueResult::BudgetExhausted
                } else {
                    EnqueueResult::AlreadyInFlight
                },
                enqueued_count: 0,
                has_more_not_in_flight,
            };
        }

        let count = newly_reserved.len();
        self.active_jobs.fetch_add(1, Ordering::SeqCst);
        let guard = InFlightJobGuard {
            in_flight: self.in_flight.clone(),
            active_jobs: self.active_jobs.clone(),
            idle_notify: self.idle_notify.clone(),
            article_id: job.article_id.clone(),
            expected_content_revision: job.expected_content_revision,
            expected_trash_generation: job.expected_trash_generation,
            remaining_urls: newly_reserved.clone(),
        };
        let internal = InternalImageJob {
            job: ImageJob {
                article_id: job.article_id,
                expected_content_revision: job.expected_content_revision,
                expected_trash_generation: job.expected_trash_generation,
                urls: newly_reserved,
                kind: job.kind,
            },
            guard,
        };

        match tx.try_send(internal) {
            Ok(()) => EnqueueOutcome {
                result: EnqueueResult::Enqueued,
                enqueued_count: count,
                has_more_not_in_flight,
            },
            Err(TrySendError::Full(rejected)) => {
                // Dropping `rejected` runs `InFlightJobGuard::drop` and immediately releases keys
                drop(rejected);
                EnqueueOutcome {
                    result: EnqueueResult::QueueFull,
                    enqueued_count: 0,
                    has_more_not_in_flight: true,
                }
            }
            Err(TrySendError::Closed(rejected)) => {
                drop(rejected);
                EnqueueOutcome {
                    result: EnqueueResult::Closed,
                    enqueued_count: 0,
                    has_more_not_in_flight: true,
                }
            }
        }
    }

    pub fn enqueue_clip(&self, job: ImageJob) -> EnqueueResult {
        let cap = job.urls.len();
        self.enqueue_on_channel_budgeted(&self.clip_tx, job, cap)
            .result
    }

    pub fn enqueue_clip_with_count(&self, job: ImageJob) -> (EnqueueResult, usize) {
        let cap = job.urls.len();
        let out = self.enqueue_on_channel_budgeted(&self.clip_tx, job, cap);
        (out.result, out.enqueued_count)
    }

    pub fn enqueue_rss(&self, job: ImageJob) -> EnqueueResult {
        let cap = job.urls.len();
        self.enqueue_on_channel_budgeted(&self.rss_tx, job, cap)
            .result
    }

    pub fn enqueue_rss_budgeted(&self, job: ImageJob, max_count: usize) -> EnqueueOutcome {
        self.enqueue_on_channel_budgeted(&self.rss_tx, job, max_count)
    }

    #[cfg(test)]
    pub async fn wait_until_idle(&self, timeout: Duration) -> bool {
        let fut = async {
            loop {
                let notified = self.idle_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.active_jobs.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, fut).await.is_ok()
    }

    #[cfg(test)]
    pub(crate) fn new_with_channels_for_test(
        clip_cap: usize,
        rss_cap: usize,
    ) -> (
        Self,
        tokio_mpsc::Receiver<InternalImageJob>,
        tokio_mpsc::Receiver<InternalImageJob>,
    ) {
        let (clip_tx, clip_rx) = tokio_mpsc::channel(clip_cap.max(1));
        let (rss_tx, rss_rx) = tokio_mpsc::channel(rss_cap.max(1));
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let active_jobs = Arc::new(AtomicUsize::new(0));
        let idle_notify = Arc::new(Notify::new());
        (
            Self {
                clip_tx,
                rss_tx,
                in_flight,
                active_jobs,
                idle_notify,
            },
            clip_rx,
            rss_rx,
        )
    }
}

fn is_permanent_media_error(err: &str) -> bool {
    if err.starts_with("HTTP status 4")
        && !err.starts_with("HTTP status 408")
        && !err.starts_with("HTTP status 429")
    {
        return true;
    }
    err.starts_with("Blocked ")
        || err.starts_with("Invalid URL")
        || err.starts_with("Disallowed URL scheme")
        || err.starts_with("URL must not be empty")
        || err.starts_with("URL exceeds ")
        || err.starts_with("URL missing host")
        || err.starts_with("Invalid host ")
        || err.contains("exceeds 5 MiB")
        || err.contains("exceeded 5 MiB")
        || err.contains("byte limit")
        || err.contains("decompressed limit")
        || err.contains("safe decode budget")
        || err.starts_with("Empty image payload")
        || err.starts_with("Unrecognized image format")
        || err.starts_with("Unsupported image format")
        || err.starts_with("Failed reading image dimensions")
        || err.starts_with("Failed decoding image")
}

async fn process_image_job(
    db: Database,
    notify: MediaReady,
    mut internal_job: InternalImageJob,
    allow_loopback_for_test: bool,
) {
    let media_root = db.media_root().to_path_buf();
    let article_id = internal_job.job.article_id.clone();
    let generation = internal_job.job.expected_trash_generation;
    let expected_rev = internal_job.job.expected_content_revision;
    let kind = internal_job.job.kind.clone();
    let urls = std::mem::take(&mut internal_job.job.urls);
    let mut cached_any = false;

    for url in urls {
        // P1-3 / P2-1: Re-verify DB eligibility (revision, already cached, feed active/enabled,
        // pending-media backoff & retry budget) immediately BEFORE issuing any HTTP request.
        let now_ms = chrono::Utc::now().timestamp_millis();
        match db
            .check_media_download_eligibility(
                generation,
                article_id.clone(),
                expected_rev,
                url.clone(),
                kind.clone(),
                now_ms,
            )
            .await
        {
            Ok(MediaDownloadEligibility::Proceed) => {}
            Ok(MediaDownloadEligibility::Skip) => {
                internal_job.guard.release_url(&url);
                continue;
            }
            Ok(MediaDownloadEligibility::AbortStaleRevision) => {
                // Article deleted or content_revision changed; abort remaining URLs immediately.
                break;
            }
            Err(_) => {
                internal_job.guard.release_url(&url);
                continue;
            }
        }

        let download_res = download_and_cache_image_inner(
            media_root.clone(),
            url.clone(),
            allow_loopback_for_test,
        )
        .await;
        let (error, permanent) = match download_res {
            Ok(cached) => match db
                .attach_downloaded_media(
                    generation,
                    article_id.clone(),
                    expected_rev,
                    cached,
                    kind.clone(),
                )
                .await
            {
                Ok(true) => {
                    cached_any = true;
                    internal_job.guard.release_url(&url);
                    continue;
                }
                Ok(false) => {
                    // A different instance won this URL, or the revision changed.
                    // The next preflight aborts stale jobs before any further GET.
                    internal_job.guard.release_url(&url);
                    continue;
                }
                Err(e) if matches!(e.as_str(), "StaleGeneration" | "ArticleUnavailable") => return,
                Err(e) => (e, false),
            },
            Err(e) => {
                let permanent = is_permanent_media_error(&e);
                (e, permanent)
            }
        };
        if db
            .record_pending_media_failure(
                generation,
                article_id.clone(),
                expected_rev,
                url.clone(),
                error,
                permanent,
            )
            .await
            .unwrap_or(false)
        {
            // The cover promotion is committed. Do not delay its event behind
            // another download. Retain the final batch refresh as well.
            notify(&article_id, generation);
            cached_any = true;
        }
        internal_job.guard.release_url(&url);
    }

    if cached_any
        && db
            .require_active(article_id.clone(), generation)
            .await
            .is_ok()
    {
        notify(&article_id, generation);
    }
}

pub fn is_valid_sha256_hex(input: &str) -> bool {
    input.len() == 64 && input.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || v4.is_unspecified()
                || o[0] == 0
                || o[0] >= 240
                || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || is_fake_ip(v4)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_forbidden_ip(IpAddr::V4(v4));
            }
            let segs = v6.segments();
            // Deprecated IPv4-compatible IPv6 ::a.b.c.d
            if segs[0..6] == [0, 0, 0, 0, 0, 0] && !(segs[6] == 0 && segs[7] <= 1) {
                let v4 = Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                return is_forbidden_ip(IpAddr::V4(v4));
            }
            // NAT64: block all RFC 8215 local-use 64:ff9b:1::/48.
            // For well-known 64:ff9b::/96 recurse on the embedded IPv4.
            if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001 {
                return true;
            }
            if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
                let v4 = Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                return is_forbidden_ip(IpAddr::V4(v4));
            }
            // 6to4 prefix 2002::/16 embedding IPv4
            if segs[0] == 0x2002 {
                let v4 = Ipv4Addr::new(
                    (segs[1] >> 8) as u8,
                    (segs[1] & 0xff) as u8,
                    (segs[2] >> 8) as u8,
                    (segs[2] & 0xff) as u8,
                );
                if is_forbidden_ip(IpAddr::V4(v4)) {
                    return true;
                }
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (segs[0] & 0xffc0) == 0xfe80 // Link-local fe80::/10
                || (segs[0] & 0xffc0) == 0xfec0 // Deprecated site-local fec0::/10
                || (segs[0] == 0x2001 && segs[1] == 0x0db8) // Documentation 2001:db8::/32
        }
    }
}

/// Validates syntactic and host-level SSRF rules for public HTTP(S) URLs:
/// - Rejects empty URLs and URLs > 2048 bytes
/// - Allows only `http` / `https`
/// - Rejects embedded username / password
/// - Normalizes trailing host dots and rejects `localhost`, `*.localhost`, `local`, `*.local`
/// - Rejects private / loopback / link-local / CGNAT / ULA / documentation / multicast IP literals
pub fn validate_public_http_url(raw_url: &str) -> Result<Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".to_string());
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(format!("URL exceeds {MAX_URL_BYTES} byte limit"));
    }

    let mut parsed = Url::parse(trimmed).map_err(|e| format!("Invalid URL: {e}"))?;
    if crate::url_norm::is_internal_source(&parsed) {
        return Err("Blocked internal clip source".into());
    }
    match parsed.scheme() {
        "http" | "https" => {}
        scheme => return Err(format!("Disallowed URL scheme: {scheme}")),
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Blocked URL with embedded credentials".to_string());
    }

    let host_owned = parsed
        .host_str()
        .ok_or_else(|| "URL missing host".to_string())?
        .to_string();

    if host_owned.ends_with("..") {
        return Err(format!("Invalid host with repeated trailing dots: {host_owned}"));
    }

    let had_trailing_dot = host_owned.ends_with('.');
    let normalized_host = host_owned.trim_end_matches('.').to_ascii_lowercase();
    if normalized_host.is_empty() {
        return Err("URL host is empty after normalization".to_string());
    }

    if normalized_host == "localhost"
        || normalized_host.ends_with(".localhost")
        || normalized_host == "local"
        || normalized_host.ends_with(".local")
        || normalized_host == "invalid"
        || normalized_host.ends_with(".invalid")
    {
        return Err(format!("Blocked private/local host: {normalized_host}"));
    }

    match parsed.host() {
        Some(Host::Ipv4(v4)) => {
            if is_forbidden_ip(IpAddr::V4(v4)) {
                return Err(format!("Blocked non-public IPv4 address: {v4}"));
            }
        }
        Some(Host::Ipv6(v6)) => {
            if is_forbidden_ip(IpAddr::V6(v6)) {
                return Err(format!("Blocked non-public IPv6 address: {v6}"));
            }
        }
        Some(Host::Domain(_)) => {
            // Also catch IPv4 literals disguised with trailing dot such as `127.0.0.1.`
            if let Ok(ip) = normalized_host.parse::<IpAddr>() {
                if is_forbidden_ip(ip) {
                    return Err(format!("Blocked non-public IP address: {ip}"));
                }
            }
            if had_trailing_dot {
                parsed
                    .set_host(Some(&normalized_host))
                    .map_err(|e| format!("Failed normalizing trailing dot host: {e}"))?;
            }
        }
        None => return Err("URL missing host".to_string()),
    }

    Ok(parsed)
}

fn is_fake_ip(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [198, 18 | 19, _, _])
}

fn is_eligible_fake_ip_domain(normalized_ascii_host: &str) -> bool {
    let Some((_, tld)) = normalized_ascii_host.rsplit_once('.') else {
        return false;
    };
    normalized_ascii_host.len() <= 253
        && tld.len() >= 2
        && !tld.bytes().all(|c| c.is_ascii_digit())
        && !matches!(
            tld,
            "localhost"
                | "local"
                | "invalid"
                | "internal"
                | "arpa"
                | "lan"
                | "localdomain"
                | "corp"
                | "home"
                | "intranet"
                | "private"
                | "test"
                | "example"
        )
        && normalized_ascii_host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct QualifiedUtun {
    name: String,
    local_ip: Ipv4Addr,
}

#[derive(Default)]
struct InterfaceSnapshot {
    forbidden_local_v4: HashSet<Ipv4Addr>,
    qualified_utuns: Vec<QualifiedUtun>,
}

#[cfg(any(target_os = "macos", test))]
struct InterfaceRow {
    name: String,
    up: bool,
    running: bool,
    point_to_point: bool,
    addr: Option<Ipv4Addr>,
    dst: Option<Ipv4Addr>,
}

#[cfg(any(target_os = "macos", test))]
fn classify_interfaces(rows: impl IntoIterator<Item = InterfaceRow>) -> InterfaceSnapshot {
    let mut forbidden_local_v4 = HashSet::new();
    let mut local_ip_owners = std::collections::HashMap::<Ipv4Addr, HashSet<String>>::new();
    let mut candidates = HashSet::new();
    // Include down interfaces and point-to-point peers even when they aren't candidates.
    for row in rows {
        if row.point_to_point {
            if let Some(dst) = row.dst {
                forbidden_local_v4.insert(dst);
            }
        }
        let Some(local_ip) = row.addr else { continue };
        forbidden_local_v4.insert(local_ip);
        local_ip_owners
            .entry(local_ip)
            .or_default()
            .insert(row.name.clone());
        if row.up
            && row.running
            && row.point_to_point
            && is_fake_ip(local_ip)
            && row
                .name
                .strip_prefix("utun")
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            candidates.insert(QualifiedUtun {
                name: row.name,
                local_ip,
            });
        }
    }
    // Only the completed owner map can disambiguate a source shared by two interfaces.
    let qualified_utuns = candidates
        .into_iter()
        .filter(|tun| {
            let owners = &local_ip_owners[&tun.local_ip];
            owners.len() == 1 && owners.contains(&tun.name)
        })
        .collect();
    InterfaceSnapshot {
        forbidden_local_v4,
        qualified_utuns,
    }
}

#[cfg(target_os = "macos")]
fn interface_snapshot() -> Result<InterfaceSnapshot, String> {
    struct List(*mut libc::ifaddrs);
    impl Drop for List {
        fn drop(&mut self) {
            // SAFETY: sole owner of the non-null list returned on success.
            unsafe { libc::freeifaddrs(self.0) }
        }
    }

    // SAFETY: caller supplies a nullable address from the live getifaddrs list.
    unsafe fn ipv4(addr: *const libc::sockaddr) -> Option<Ipv4Addr> {
        if addr.is_null()
            || (*addr).sa_family != libc::AF_INET as libc::sa_family_t
            || ((*addr).sa_len as usize) < std::mem::size_of::<libc::sockaddr_in>()
        {
            return None;
        }
        let sin = addr.cast::<libc::sockaddr_in>().read_unaligned();
        Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
    }

    let mut head = std::ptr::null_mut();
    // SAFETY: getifaddrs initializes head on success. All borrowed fields are read
    // before List drops. Only owned names and copied addresses leave this block.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return Err(format!(
                "getifaddrs failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if head.is_null() {
            return Err("Empty getifaddrs list".into());
        }
        let list = List(head);
        let mut ptr = list.0;
        let mut rows = Vec::new();
        while let Some(row) = ptr.as_ref() {
            ptr = row.ifa_next;
            if row.ifa_name.is_null() {
                return Err("Missing interface name".into());
            }
            let name = std::ffi::CStr::from_ptr(row.ifa_name)
                .to_str()
                .map_err(|_| "Invalid interface name")?
                .to_owned();
            let has = |flag: libc::c_int| row.ifa_flags & (flag as libc::c_uint) != 0;
            let point_to_point = has(libc::IFF_POINTOPOINT);
            rows.push(InterfaceRow {
                name,
                up: has(libc::IFF_UP),
                running: has(libc::IFF_RUNNING),
                point_to_point,
                addr: ipv4(row.ifa_addr),
                dst: if point_to_point {
                    ipv4(row.ifa_dstaddr)
                } else {
                    None
                },
            });
        }
        Ok(classify_interfaces(rows))
    }
}

#[cfg(not(target_os = "macos"))]
fn interface_snapshot() -> Result<InterfaceSnapshot, String> {
    Ok(InterfaceSnapshot::default())
}

// UDP connect + local_addr checks kernel source selection consistency only.
// It sends no payload and does not prove the outgoing interface index.
fn probe_kernel_source_ipv4(target: Ipv4Addr, port: u16) -> Result<Ipv4Addr, String> {
    let failure = |e| format!("Kernel source probe failed: {e}");
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(failure)?;
    socket.connect((target, port)).map_err(failure)?;
    match socket.local_addr().map_err(failure)?.ip() {
        IpAddr::V4(ip) => Ok(ip),
        _ => Err("Unexpected IPv6 source for IPv4 probe".into()),
    }
}

#[derive(Debug)]
struct ValidatedResolution {
    host: String,
    addrs: Vec<SocketAddr>,
    verified_tun: Option<QualifiedUtun>,
}

fn validate_resolution(
    url: &Url,
    addrs: Vec<SocketAddr>,
    allow_loopback_for_test: bool,
    is_macos: bool,
    snapshot: impl FnOnce() -> Result<InterfaceSnapshot, String>,
    probe: impl Fn(Ipv4Addr, u16) -> Result<Ipv4Addr, String>,
) -> Result<ValidatedResolution, String> {
    let host = url.host_str().ok_or("URL missing host")?.to_owned();
    if addrs.is_empty() {
        return Err(format!("No DNS records for host {host}"));
    }
    let mut fake = Vec::new();
    for addr in &addrs {
        // Never unwrap an IPv6 embedding for the exception.
        match addr.ip() {
            IpAddr::V4(ip) if is_fake_ip(ip) => fake.push((ip, addr.port())),
            ip if cfg!(test) && allow_loopback_for_test && ip.is_loopback() => (),
            ip if is_forbidden_ip(ip) => {
                return Err(format!("Blocked non-public IP {ip} for host {host}"))
            }
            _ => (),
        }
    }
    if fake.is_empty() {
        return Ok(ValidatedResolution {
            host,
            addrs,
            verified_tun: None,
        });
    }
    if !is_macos
        || !matches!(url.host(), Some(Host::Domain(_)))
        || !is_eligible_fake_ip_domain(&host)
        || fake.len() != addrs.len()
        || fake
            .iter()
            .any(|(ip, _)| matches!(ip.octets(), [198, 18, 0, 0 | 1] | [198, 19, 255, 255]))
    {
        return Err(format!("Blocked ineligible Fake-IP resolution for {host}"));
    }
    let snapshot = snapshot().map_err(|e| format!("TUN snapshot unavailable: {e}"))?;
    if fake
        .iter()
        .any(|(ip, _)| snapshot.forbidden_local_v4.contains(ip))
    {
        return Err(format!("Blocked local interface or peer for {host}"));
    }
    if snapshot.qualified_utuns.is_empty() {
        return Err("No qualified utun available".into());
    }
    let mut matched = None;
    for (target, port) in fake {
        let source = probe(target, port).map_err(|e| format!("TUN source unavailable: {e}"))?;
        let tun = snapshot
            .qualified_utuns
            .iter()
            .find(|tun| tun.local_ip == source)
            .ok_or("Source does not match a qualified utun")?;
        if matched.is_some_and(|prev| prev != tun) {
            return Err("Inconsistent utun sources".into());
        }
        matched = Some(tun);
    }
    Ok(ValidatedResolution {
        host,
        addrs,
        verified_tun: matched.cloned(),
    })
}

struct RejectFallbackDnsResolver;

impl reqwest::dns::Resolve for RejectFallbackDnsResolver {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async { Err("DNS override miss".into()) })
    }
}

fn retryable_transport_error(error: &reqwest::Error) -> bool {
    use std::error::Error;
    if error.is_builder()
        || error.is_redirect()
        || error.is_decode()
        || error.is_body()
        || error.is_status()
    {
        return false;
    }
    if error.is_connect() || error.is_timeout() {
        return true;
    }
    // A generic request error can also be a protocol error. Require an
    // underlying I/O failure before retrying a pre-header request.
    if error.is_request() {
        let mut source = error.source();
        while let Some(cause) = source {
            if cause.is::<std::io::Error>() {
                return true;
            }
            source = cause.source();
        }
    }
    false
}

async fn send_validated(
    current: &Url,
    headers: HeaderMap,
    resolution: ValidatedResolution,
    deadline: tokio::time::Instant,
) -> Result<reqwest::Response, String> {
    if current.host_str() != Some(resolution.host.as_str()) {
        return Err("Blocked HTTP host mismatch after DNS validation".into());
    }
    let attempts = build_address_family_attempts(&resolution.addrs);
    let mut last_error = "No resolved addresses".to_string();
    for (i, family_addrs) in attempts.iter().enumerate() {
        let builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .dns_resolver(Arc::new(RejectFallbackDnsResolver))
            .resolve_to_addrs(&resolution.host, family_addrs)
            .default_headers(headers.clone());

        // TCB: only for verified macOS 198.18/15 utun answers, trust the local
        // TUN proxy for real upstream DNS and private-network isolation. IP_BOUND_IF
        // plus the source bind constrains TCP and narrows (cannot eliminate) switch
        // races. Ordinary requests retain the original SSRF policy.
        #[cfg(target_os = "macos")]
        let builder = if let Some(ref tun) = resolution.verified_tun {
            builder
                .interface(&tun.name)
                .local_address(IpAddr::V4(tun.local_ip))
        } else {
            builder
        };
        #[cfg(not(target_os = "macos"))]
        if resolution.verified_tun.is_some() {
            return Err("Blocked unsupported TUN binding".into());
        }

        let client = builder
            .build()
            .map_err(|e| format!("HTTP client build error: {e}"))?;
        let now = tokio::time::Instant::now();
        let header_deadline = if i == 0 && attempts.len() > 1 {
            now + Duration::from_secs(10).min(deadline.saturating_duration_since(now) / 2)
        } else {
            deadline
        };
        // Only transport failures before headers can retry. The outer timeout
        // continues to bound all redirects and the entire body stream.
        match tokio::time::timeout_at(header_deadline, client.get(current.clone()).send()).await {
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(e)) if retryable_transport_error(&e) => {
                last_error = format!("HTTP request failed: {e}")
            }
            Ok(Err(e)) => return Err(format!("HTTP request failed: {e}")),
            Err(_) => last_error = "HTTP response headers timed out".into(),
        }
        if resolution.verified_tun.is_some() {
            break;
        }
    }
    Err(last_error)
}

async fn resolve_and_validate_url(
    url: &Url,
    allow_loopback_for_test: bool,
) -> Result<ValidatedResolution, String> {
    let host = url
        .host_str()
        .ok_or_else(|| "URL missing host".to_string())?
        .trim_end_matches('.')
        .to_string();

    if !allow_loopback_for_test {
        let lower = host.to_ascii_lowercase();
        if lower == "localhost"
            || lower.ends_with(".localhost")
            || lower == "local"
            || lower.ends_with(".local")
            || lower == "invalid"
            || lower.ends_with(".invalid")
        {
            return Err(format!("Blocked private host: {host}"));
        }
    }

    let port = url
        .port_or_known_default()
        .ok_or_else(|| "Unable to determine URL port".to_string())?;

    // Strip IPv6 brackets for lookup_host if present
    let lookup_target = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&host);

    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((lookup_target, port))
        .await
        .map_err(|e| format!("DNS resolution failed for {host}: {e}"))?
        .collect();

    validate_resolution(
        url,
        addrs,
        allow_loopback_for_test,
        cfg!(target_os = "macos"),
        interface_snapshot,
        probe_kernel_source_ipv4,
    )
}

/// Strictly sends fixed origin-only Referers ONLY to known anti-hotlink CDNs.
/// NEVER forwards the user's article URL (prevents leaking private paths/query tokens/fragments).
pub fn fixed_referer_for_cdn(image_url: &Url) -> Option<&'static str> {
    let host = image_url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.ends_with(".qpic.cn") || host == "mmbiz.qpic.cn" || host.ends_with(".weixin.qq.com") {
        return Some("https://mp.weixin.qq.com/");
    }
    if host.ends_with(".zhimg.com") {
        return Some("https://zhuanlan.zhihu.com/");
    }
    None
}

fn header_str(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub async fn fetch_http_bytes_ssrf_safe(
    raw_url: &str,
    opts: SafeHttpOptions,
) -> Result<SafeHttpResponse, String> {
    tokio::time::timeout(
        TOTAL_FETCH_TIMEOUT,
        fetch_http_bytes_inner(raw_url, opts, false),
    )
    .await
    .map_err(|_| "HTTP request timed out (25s limit)".to_string())?
}

fn urls_match_conditional_target(current: &Url, target: &Url) -> bool {
    current.origin() == target.origin()
        && current.path() == target.path()
        && current.query() == target.query()
}

/// Partitions already-SSRF-validated socket addresses into IPv4-first, then IPv6 groups.
/// On dual-stack hosts where IPv6 resets during TLS handshake (common behind ISP/VPN routes),
/// attempting validated IPv4 addresses first avoids spurious failures while preserving full
/// fallback to validated IPv6 addresses when IPv4 is unavailable or fails at transport level.
fn build_address_family_attempts(addrs: &[SocketAddr]) -> Vec<Vec<SocketAddr>> {
    let v4: Vec<SocketAddr> = addrs.iter().copied().filter(|a| a.is_ipv4()).collect();
    let v6: Vec<SocketAddr> = addrs.iter().copied().filter(|a| a.is_ipv6()).collect();
    let mut attempts = Vec::with_capacity(2);
    if !v4.is_empty() {
        attempts.push(v4);
    }
    if !v6.is_empty() {
        attempts.push(v6);
    }
    attempts
}

async fn fetch_http_bytes_inner(
    raw_url: &str,
    opts: SafeHttpOptions,
    allow_loopback_for_test: bool,
) -> Result<SafeHttpResponse, String> {
    fetch_with_hops(
        raw_url,
        opts,
        allow_loopback_for_test,
        |url, headers, deadline| async move {
            let resolution = resolve_and_validate_url(&url, allow_loopback_for_test).await?;
            send_validated(&url, headers, resolution, deadline).await
        },
    )
    .await
}

async fn fetch_with_hops<F>(
    raw_url: &str,
    opts: SafeHttpOptions,
    allow_loopback_for_test: bool,
    mut send_hop: impl FnMut(Url, HeaderMap, tokio::time::Instant) -> F,
) -> Result<SafeHttpResponse, String>
where
    F: std::future::Future<Output = Result<reqwest::Response, String>>,
{
    let deadline = tokio::time::Instant::now() + TOTAL_FETCH_TIMEOUT;
    let max_bytes = if opts.max_bytes == 0 {
        MAX_HTTP_BODY_BYTES
    } else {
        opts.max_bytes.min(MAX_FULLTEXT_RAW_HTML_BYTES)
    };

    let mut current = if allow_loopback_for_test {
        validate_url_for_test(raw_url)?
    } else {
        validate_public_http_url(raw_url)?
    };
    let conditional_target: Option<Url> = match opts.conditional_target_url.as_deref() {
        Some(raw_target) => {
            if allow_loopback_for_test {
                validate_url_for_test(raw_target).ok()
            } else {
                validate_public_http_url(raw_target).ok()
            }
        }
        None => Some(current.clone()),
    };

    for _hop in 0..=MAX_REDIRECTS {
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15",
            ),
        );
        if let Some(accept) = opts.accept {
            if let Ok(v) = HeaderValue::from_str(accept) {
                headers.insert(ACCEPT, v);
            }
        }
        if opts.send_cdn_referer {
            if let Some(ref_val) = fixed_referer_for_cdn(&current) {
                headers.insert(REFERER, HeaderValue::from_static(ref_val));
            }
        }
        // Only send conditional validators when this hop matches the bound etag_source_url
        // (or initial URL when no explicit target was provided).
        let mut sent_conditional_headers = false;
        if conditional_target
            .as_ref()
            .map(|t| urls_match_conditional_target(&current, t))
            .unwrap_or(false)
        {
            if let Some(ref etag) = opts.if_none_match {
                let trimmed = etag.trim();
                if !trimmed.is_empty() {
                    if let Ok(v) = HeaderValue::from_str(trimmed) {
                        headers.insert(IF_NONE_MATCH, v);
                        sent_conditional_headers = true;
                    }
                }
            }
            if let Some(ref lm) = opts.if_modified_since {
                let trimmed = lm.trim();
                if !trimmed.is_empty() {
                    if let Ok(v) = HeaderValue::from_str(trimmed) {
                        headers.insert(IF_MODIFIED_SINCE, v);
                        sent_conditional_headers = true;
                    }
                }
            }
        }

        let mut resp = send_hop(current.clone(), headers, deadline).await?;

        // CRITICAL: Check 304 Not Modified BEFORE `is_redirection()` (304 is in 300..400)!
        // Reject HTTP 304 unless conditional validators were actually sent on this hop.
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            if !sent_conditional_headers {
                return Err(
                    "HTTP 304 Not Modified rejected: no conditional headers were sent on this hop"
                        .to_string(),
                );
            }
            let etag = header_str(resp.headers(), ETAG);
            let last_modified = header_str(resp.headers(), LAST_MODIFIED);
            return Ok(SafeHttpResponse::NotModified {
                etag,
                last_modified,
            });
        }

        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Redirect missing Location header".to_string())?;
            let joined = current
                .join(loc)
                .map_err(|e| format!("Invalid redirect URL: {e}"))?;
            current = if allow_loopback_for_test {
                validate_url_for_test(joined.as_str())?
            } else {
                validate_public_http_url(joined.as_str())?
            };
            continue;
        }

        if !resp.status().is_success() {
            return Err(format!("HTTP status {}", resp.status()));
        }

        if let Some(len) = resp.content_length() {
            if len as usize > max_bytes {
                return Err(format!(
                    "Response exceeds {} byte limit ({len} bytes)",
                    max_bytes
                ));
            }
        }

        let content_type = header_str(resp.headers(), reqwest::header::CONTENT_TYPE);
        let etag = header_str(resp.headers(), ETAG);
        let last_modified = header_str(resp.headers(), LAST_MODIFIED);

        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("HTTP stream error: {e}"))?
        {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!(
                    "Response exceeded {} byte decompressed limit during download",
                    max_bytes
                ));
            }
            bytes.extend_from_slice(&chunk);
        }

        return Ok(SafeHttpResponse::Ok {
            final_url: current.to_string(),
            content_type,
            etag,
            last_modified,
            bytes,
        });
    }

    Err("Too many redirects while fetching URL".to_string())
}

fn validate_url_for_test(raw_url: &str) -> Result<Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
        return Err("Invalid test URL length".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("Invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Disallowed scheme".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Blocked URL with embedded credentials".to_string());
    }
    Ok(parsed)
}

#[cfg(test)]
pub(crate) async fn fetch_http_bytes_allow_loopback_for_test(
    raw_url: &str,
    opts: SafeHttpOptions,
) -> Result<SafeHttpResponse, String> {
    tokio::time::timeout(
        TOTAL_FETCH_TIMEOUT,
        fetch_http_bytes_inner(raw_url, opts, true),
    )
    .await
    .map_err(|_| "HTTP request timed out".to_string())?
}

async fn fetch_image_bytes_inner(
    raw_url: &str,
    allow_loopback_for_test: bool,
) -> Result<Vec<u8>, String> {
    let opts = SafeHttpOptions {
        accept: Some("image/*,*/*;q=0.8"),
        max_bytes: MAX_IMAGE_BYTES,
        send_cdn_referer: true,
        ..Default::default()
    };
    let resp = if allow_loopback_for_test {
        tokio::time::timeout(
            TOTAL_FETCH_TIMEOUT,
            fetch_http_bytes_inner(raw_url, opts, true),
        )
        .await
        .map_err(|_| "HTTP request timed out (25s limit)".to_string())??
    } else {
        fetch_http_bytes_ssrf_safe(raw_url, opts).await?
    };

    match resp {
        SafeHttpResponse::Ok { bytes, .. } => Ok(bytes),
        SafeHttpResponse::NotModified { .. } => Err("Unexpected 304 for image fetch".to_string()),
    }
}

// Remote and inline re-encodes share this bound. Keep the permit in the
// blocking closure so dropping the async caller cannot bypass the limit.
static MEDIA_CPU: Semaphore = Semaphore::const_new(GLOBAL_MEDIA_CONCURRENCY);

pub(crate) async fn run_media_cpu<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let permit = MEDIA_CPU.acquire().await.map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|e| format!("Media worker join error: {e}"))?
}

pub(crate) struct InlineBudget {
    pub pixels: u64,
    pub attempts: usize,
    pub output_bytes: usize,
}

impl Default for InlineBudget {
    fn default() -> Self {
        Self {
            pixels: 2 * MAX_IMAGE_PIXELS,
            attempts: MAX_IMAGES_PER_ARTICLE,
            output_bytes: 20 * 1024 * 1024,
        }
    }
}

pub(crate) struct PreparedImage {
    pub media: CachedMedia,
    original: Vec<u8>,
    preview: Option<Vec<u8>>,
}

// Created in document order by the Markdown pass. Only the remote partition
// is passed to the queue and pending table.
#[derive(Default)]
pub(crate) struct FullTextMedia {
    pub remote_urls: Vec<String>,
    pub inline: Vec<PreparedImage>,
    pub ordered_urls: Vec<String>,
}

struct StagedFile {
    temp: PathBuf,
    target: PathBuf,
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temp);
    }
}

pub(crate) struct StagedMedia {
    root: PathBuf,
    files: Vec<StagedFile>,
}

impl StagedMedia {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            files: Vec::new(),
        }
    }

    pub fn stage(&mut self, prepared: PreparedImage) -> Result<CachedMedia, String> {
        let media = prepared.media;
        self.write_temp(self.root.join(&media.original_rel_path), &prepared.original)?;
        if let Some(bytes) = prepared.preview {
            self.write_temp(self.root.join(&media.preview_rel_path), &bytes)?;
        }
        Ok(media)
    }

    fn write_temp(&mut self, target: PathBuf, bytes: &[u8]) -> Result<(), String> {
        let parent = target.parent().ok_or("Missing media parent")?;
        fs::create_dir_all(parent).map_err(|e| format!("Create media directory: {e}"))?;
        let temp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .map_err(|e| format!("Create temp media file failed: {e}"))?;
        self.files.push(StagedFile { temp, target });
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("Write/sync temp media file failed: {e}"))
    }

    // Global order: process mutex -> media file lock -> SQLite BEGIN IMMEDIATE.
    // Inline callers retain this guard until commit or rollback. Remote callers
    // commit publication and release both locks BEFORE enqueueing a DB write.
    pub fn publish(&self) -> Result<PublishedMedia, String> {
        self.publish_with(|src, dst| fs::hard_link(src, dst))
    }

    fn publish_with(
        &self,
        link: impl Fn(&Path, &Path) -> std::io::Result<()>,
    ) -> Result<PublishedMedia, String> {
        static PUBLICATION: Mutex<()> = Mutex::new(());
        let local = PUBLICATION
            .lock()
            .map_err(|_| "Media publication lock poisoned")?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(".media-publish.lock"))
            .map_err(|e| format!("Open media publication lock: {e}"))?;
        lock.lock()
            .map_err(|e| format!("Acquire media publication lock: {e}"))?;
        let mut guard = PublishedMedia {
            _file: lock,
            _local: local,
            created: Vec::new(),
        };
        for file in &self.files {
            match link(&file.temp, &file.target) {
                Ok(()) => guard.created.push(file.target.clone()),
                Err(e) if link_unavailable(&e) || e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if file
                        .publish_or_repair()
                        .map_err(|e| format!("Publish media file failed: {e}"))?
                    {
                        guard.created.push(file.target.clone());
                    }
                }
                Err(e) => return Err(format!("Publish media file failed: {e}")),
            }
        }
        Ok(guard)
    }
}

impl StagedFile {
    // Both publication locks are held. The staged file is already synced in
    // the target directory. Never expose a partial copy under a SHA name.
    // Only an absent target is owned by this transaction. A repaired path
    // may already have committed readers and must survive rollback.
    fn publish_or_repair(&self) -> std::io::Result<bool> {
        use std::io::{Error, ErrorKind, Read};
        let created = match fs::symlink_metadata(&self.target) {
            Err(e) if e.kind() == ErrorKind::NotFound => true,
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_file() => return Err(Error::other("Non-regular media target")),
            Ok(meta) => {
                let mut expected = fs::File::open(&self.temp)?;
                let len = expected.metadata()?.len();
                if meta.len() == len {
                    let mut options = OpenOptions::new();
                    options.read(true);
                    #[cfg(target_os = "macos")]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        options.custom_flags(libc::O_NOFOLLOW);
                    }
                    let mut actual = options.open(&self.target)?;
                    let mut left = len;
                    let mut a = [0; 16384];
                    let mut b = [0; 16384];
                    while left > 0 {
                        let n = left.min(a.len() as u64) as usize;
                        expected.read_exact(&mut a[..n])?;
                        actual.read_exact(&mut b[..n])?;
                        if a[..n] != b[..n] {
                            break;
                        }
                        left -= n as u64;
                    }
                    if left == 0 && actual.read(&mut b[..1])? == 0 {
                        return Ok(false);
                    }
                }
                false
            }
        };
        fs::rename(&self.temp, &self.target)?;
        Ok(created)
    }
}

fn link_unavailable(err: &std::io::Error) -> bool {
    use std::io::ErrorKind::{CrossesDevices, PermissionDenied, Unsupported};
    #[cfg(target_os = "macos")]
    if matches!(
        err.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOTSUP | libc::EXDEV | libc::EPERM)
    ) {
        return true;
    }
    matches!(err.kind(), Unsupported | CrossesDevices | PermissionDenied)
}

pub(crate) struct PublishedMedia {
    // Drop runs rollback first, then releases the file lock and finally the mutex.
    _file: fs::File,
    _local: std::sync::MutexGuard<'static, ()>,
    created: Vec<PathBuf>,
}

impl PublishedMedia {
    pub fn commit(mut self) {
        self.created.clear();
    }
}

impl Drop for PublishedMedia {
    fn drop(&mut self) {
        for path in &self.created {
            if let Err(e) = fs::remove_file(path) {
                eprintln!("[kuu] Media rollback failed: {e}");
            }
        }
    }
}

pub fn sanitize_and_store_image(
    media_root: &Path,
    raw_bytes: &[u8],
    original_url: &str,
) -> Result<CachedMedia, String> {
    let prepared = prepare_image(raw_bytes, original_url, &mut InlineBudget::default())?;
    let mut staged = StagedMedia::new(media_root);
    let media = staged.stage(prepared)?;
    staged.publish()?.commit();
    Ok(media)
}

pub(crate) fn prepare_inline_image(
    raw: &[u8],
    budget: &mut InlineBudget,
) -> Result<PreparedImage, String> {
    let mut prepared = prepare_image(raw, "", budget)?;
    prepared.media.original_url = format!(
        "https://{KUU_INLINE_MEDIA_HOST}/sha256/{}",
        prepared.media.sha256
    );
    Ok(prepared)
}

fn prepare_image(
    raw_bytes: &[u8],
    original_url: &str,
    budget: &mut InlineBudget,
) -> Result<PreparedImage, String> {
    budget.attempts = budget
        .attempts
        .checked_sub(1)
        .ok_or("Image attempt budget exhausted")?;
    if raw_bytes.is_empty() {
        return Err("Empty image payload".to_string());
    }
    if raw_bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!("Image exceeds 5 MiB cap ({} bytes)", raw_bytes.len()));
    }

    let guessed = image::guess_format(raw_bytes)
        .map_err(|e| format!("Unrecognized image format: {e}"))?;

    match guessed {
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif => {}
        other => return Err(format!("Unsupported image format: {other:?}")),
    }

    let reader = image::ImageReader::with_format(Cursor::new(raw_bytes), guessed);
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| format!("Failed reading image dimensions: {e}"))?;
    let total_pixels = (w as u64).saturating_mul(h as u64);
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIMENSION
        || h > MAX_IMAGE_DIMENSION
        || total_pixels > MAX_IMAGE_PIXELS
    {
        return Err(format!(
            "Image dimensions/pixels exceed safe decode budget: {w}x{h} ({total_pixels} px)"
        ));
    }

    budget.pixels = budget
        .pixels
        .checked_sub(total_pixels)
        .ok_or("Cumulative image pixel budget exhausted")?;
    let decoded = image::load_from_memory_with_format(raw_bytes, guessed)
        .map_err(|e| format!("Failed decoding image: {e}"))?;
    let (width, height) = decoded.dimensions();

    let has_alpha = decoded.color().has_alpha();
    let (clean_bytes, ext, mime_type) = encode_clean_image(&decoded, has_alpha)?;

    if clean_bytes.len() > MAX_IMAGE_BYTES {
        return Err("Re-encoded image exceeded 5 MiB limit".to_string());
    }

    let sha256 = hex::encode(Sha256::digest(&clean_bytes));

    let orig_rel = format!("originals/{sha256}.{ext}");
    let mut preview = None;
    // Cap BOTH preview width and height (blocks 1400x8000 tall-strip memory spikes)
    let preview_rel = if width > PREVIEW_MAX_WIDTH || height > PREVIEW_MAX_HEIGHT {
        let preview_img = decoded.resize(
            PREVIEW_MAX_WIDTH,
            PREVIEW_MAX_HEIGHT,
            image::imageops::FilterType::Triangle,
        );
        let (preview_bytes, prev_ext, _) = encode_clean_image(&preview_img, has_alpha)?;
        if preview_bytes.len() > MAX_IMAGE_BYTES {
            return Err("Encoded preview image exceeded 5 MiB limit".to_string());
        }
        let rel = format!("previews/{sha256}.{prev_ext}");
        preview = Some(preview_bytes);
        rel
    } else {
        orig_rel.clone()
    };

    let written = clean_bytes.len() + preview.as_ref().map_or(0, Vec::len);
    budget.output_bytes = budget
        .output_bytes
        .checked_sub(written)
        .ok_or("Cumulative image output budget exhausted")?;
    let media = CachedMedia {
        sha256,
        original_url: original_url.to_string(),
        mime_type: mime_type.to_string(),
        byte_size: clean_bytes.len() as i64,
        width,
        height,
        original_rel_path: orig_rel,
        preview_rel_path: preview_rel,
    };
    Ok(PreparedImage {
        media,
        original: clean_bytes,
        preview,
    })
}

#[cfg(test)]
fn sanitize_and_store_inline_image(root: &Path, raw: &[u8]) -> Result<CachedMedia, String> {
    let mut staged = StagedMedia::new(root);
    let media = staged.stage(prepare_inline_image(raw, &mut InlineBudget::default())?)?;
    staged.publish()?.commit();
    Ok(media)
}

fn encode_clean_image(
    img: &DynamicImage,
    has_alpha: bool,
) -> Result<(Vec<u8>, &'static str, &'static str), String> {
    let mut buf = Cursor::new(Vec::new());
    if has_alpha {
        img.write_to(&mut buf, ImageFormat::Png)
            .map_err(|e| format!("PNG encode error: {e}"))?;
        Ok((buf.into_inner(), "png", "image/png"))
    } else {
        let rgb = img.to_rgb8();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 88);
        enc.encode_image(&rgb)
            .map_err(|e| format!("JPEG encode error: {e}"))?;
        Ok((buf.into_inner(), "jpg", "image/jpeg"))
    }
}

async fn download_and_cache_image_inner(
    media_root: PathBuf,
    image_url: String,
    allow_loopback_for_test: bool,
) -> Result<CachedMedia, String> {
    let raw_bytes = fetch_image_bytes_inner(&image_url, allow_loopback_for_test).await?;
    run_media_cpu(move || sanitize_and_store_image(&media_root, &raw_bytes, &image_url)).await
}

pub async fn download_and_cache_image(
    media_root: PathBuf,
    image_url: String,
) -> Result<CachedMedia, String> {
    download_and_cache_image_inner(media_root, image_url, false).await
}

#[cfg(any(test, debug_assertions))]
pub fn generate_synthetic_stress_image(media_root: &Path, idx: usize) -> Result<CachedMedia, String> {
    let width: u32 = 1200;
    let height: u32 = 640;
    let mut img = image::RgbImage::new(width, height);

    let palettes: [([u8; 3], [u8; 3]); 5] = [
        ([244, 238, 228], [88, 76, 64]),
        ([236, 241, 235], [64, 92, 74]),
        ([236, 240, 246], [62, 82, 108]),
        ([245, 237, 236], [118, 74, 70]),
        ([240, 238, 245], [84, 74, 106]),
    ];
    let (bg, fg) = palettes[idx % palettes.len()];
    let cx = (width as f32) * (0.35 + ((idx % 5) as f32) * 0.08);
    let cy = (height as f32) * 0.5;
    let outer = 165.0_f32;
    let inner = 122.0_f32;

    for (x, y, pixel) in img.enumerate_pixels_mut() {
        let dx = x as f32 - cx;
        let dy = y as f32 - cy;
        let dist = (dx * dx + dy * dy).sqrt();
        let band = ((x as usize + idx * 37) / 48).is_multiple_of(2);
        let mut color = bg;
        if dist >= inner && dist <= outer {
            color = fg;
        } else if y > height - 48 && band {
            color = [
                bg[0].saturating_sub(14),
                bg[1].saturating_sub(14),
                bg[2].saturating_sub(14),
            ];
        }
        *pixel = image::Rgb(color);
    }

    let dyn_img = DynamicImage::ImageRgb8(img);
    let mut raw = Cursor::new(Vec::new());
    dyn_img
        .write_to(&mut raw, ImageFormat::Jpeg)
        .map_err(|e| format!("Synthetic encode failed: {e}"))?;

    let synthetic_url = format!("https://stress.kuu.local/editorial-{idx:02}.jpg");
    sanitize_and_store_image(media_root, &raw.into_inner(), &synthetic_url)
}

#[cfg(target_os = "macos")]
pub(crate) fn open_cached_file(root: &Path, dir: &str, name: &str) -> std::io::Result<fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;

    // Pin the media root, then open one component at a time. O_NONBLOCK
    // also avoids blocking on an unexpected FIFO before the handle check.
    let root = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    let child = |parent: &fs::File, part: &str, flags| {
        let part = CString::new(part)?;
        // SAFETY: parent and the NUL-terminated single component outlive openat.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                part.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | flags,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh descriptor. Transfer ownership once.
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    };
    let directory = child(&root, dir, libc::O_DIRECTORY)?;
    child(&directory, name, libc::O_NONBLOCK)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn open_cached_file(root: &Path, dir: &str, name: &str) -> std::io::Result<fs::File> {
    // Portable fallback checks static links. Metadata and bytes below always
    // come from the same handle, but only Darwin pins directory components.
    let directory = root.join(dir);
    let path = directory.join(name);
    if !root.symlink_metadata()?.is_dir()
        || !directory.symlink_metadata()?.is_dir()
        || !path.symlink_metadata()?.is_file()
    {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    fs::File::open(path)
}

pub fn read_cached_media_bytes(
    media_root: &Path,
    variant: &str,
    sha256: &str,
) -> Result<(Vec<u8>, &'static str), String> {
    if !is_valid_sha256_hex(sha256) {
        return Err("Invalid media hash".to_string());
    }

    let dirs: &[&str] = match variant {
        "preview" => &["previews", "originals"],
        "original" => &["originals"],
        _ => return Err("Invalid media variant".to_string()),
    };

    for dir in dirs {
        for (ext, mime) in [("jpg", "image/jpeg"), ("png", "image/png")] {
            use std::io::Read;
            let file = match open_cached_file(media_root, dir, &format!("{sha256}.{ext}")) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("Open media failed: {e}")),
            };
            let meta = file
                .metadata()
                .map_err(|e| format!("Stat media failed: {e}"))?;
            if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_BYTES as u64 {
                return Err("Invalid media file or size".into());
            }
            let mut bytes = Vec::with_capacity(meta.len() as usize);
            file.take(MAX_IMAGE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("Read media failed: {e}"))?;
            if bytes.len() as u64 != meta.len() {
                return Err("Media file size changed during read".into());
            }
            return Ok((bytes, mime));
        }
    }

    Err("Media asset not found".to_string())
}

fn collectable_media_name(name: &str, live_hashes: &HashSet<String>) -> bool {
    let temp = name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix(".tmp"))
        .is_some_and(|id| {
            uuid::Uuid::parse_str(id).is_ok_and(|u| {
                u.get_version_num() == 4
                    && u.get_variant() == uuid::Variant::RFC4122
                    && u.to_string() == id
            })
        });
    let orphan = name.rsplit_once('.').is_some_and(|(stem, ext)| {
        matches!(ext, "jpg" | "png") && is_valid_sha256_hex(stem) && !live_hashes.contains(stem)
    });
    temp || orphan
}

/// Called under the exclusive startup lock, before any media workers start.
/// Darwin pins both directories, including while enumerating and unlinking.
#[cfg(target_os = "macos")]
pub fn gc_unreferenced_media_files(media_root: &Path, live_hashes: &HashSet<String>) -> usize {
    gc_pinned_directories(media_root, live_hashes, || {})
}

#[cfg(target_os = "macos")]
fn gc_pinned_directories(
    media_root: &Path,
    live_hashes: &HashSet<String>,
    after_open: impl Fn(),
) -> usize {
    use std::ffi::{CStr, CString};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    const FLAGS: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    struct Stream(*mut libc::DIR);
    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: fdopendir transferred ownership of the open directory to us.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let Ok(path) = CString::new(media_root.as_os_str().as_bytes()) else {
        return 0;
    };
    // SAFETY: path lives through open. Successful descriptors have one owner.
    let fd = unsafe { libc::open(path.as_ptr(), FLAGS) };
    if fd < 0 {
        return 0;
    }
    // SAFETY: fd is newly returned by open and valid.
    let root = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut removed = 0;
    for child in [c"originals", c"previews"] {
        // SAFETY: the root descriptor is held throughout the loop. Child names
        // are single components. Neither open follows a symlink.
        let fd = unsafe { libc::openat(root.as_raw_fd(), child.as_ptr(), FLAGS) };
        if fd < 0 {
            continue;
        }
        // SAFETY: fd is a fresh directory descriptor. On error we still own it.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            unsafe {
                libc::close(fd);
            }
            continue;
        }
        let stream = Stream(stream);
        // SAFETY: the stream owns this descriptor until closedir.
        let fd = unsafe { libc::dirfd(stream.0) };
        if fd < 0 {
            continue;
        }
        after_open();
        loop {
            // SAFETY: the stream is live and exclusive. The entry and its name
            // are used only until the next readdir or closedir on this stream.
            let entry = unsafe { libc::readdir(stream.0) };
            if entry.is_null() {
                break;
            }
            let offset = std::mem::offset_of!(libc::dirent, d_name);
            // SAFETY: Darwin returns a variable-length record with a fixed header.
            // addr_of! avoids borrowing a full dirent or its declared 1024-byte array.
            // Bound d_namlen plus the terminator by d_reclen before slicing.
            let bytes = unsafe {
                let record_len = std::ptr::addr_of!((*entry).d_reclen).read_unaligned() as usize;
                let name_len = std::ptr::addr_of!((*entry).d_namlen).read_unaligned() as usize;
                let Some(name_end) = offset.checked_add(name_len).and_then(|n| n.checked_add(1))
                else {
                    continue;
                };
                if name_len >= 1024 || name_end > record_len {
                    continue;
                }
                let ptr = std::ptr::addr_of!((*entry).d_name).cast::<u8>();
                std::slice::from_raw_parts(ptr, name_len + 1)
            };
            // Require exactly one NUL, at the end of the bounded name.
            let Ok(name) = CStr::from_bytes_with_nul(bytes) else {
                continue;
            };
            if !name
                .to_str()
                .is_ok_and(|s| collectable_media_name(s, live_hashes))
            {
                continue;
            }
            let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: use the same still-open directory for inspection and removal.
            // unlinkat does not follow the final component even if replaced.
            unsafe {
                if libc::fstatat(
                    fd,
                    name.as_ptr(),
                    stat.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                ) == 0
                    && stat.assume_init().st_mode & libc::S_IFMT == libc::S_IFREG
                    && libc::unlinkat(fd, name.as_ptr(), 0) == 0
                {
                    removed += 1;
                }
            }
        }
    }
    removed
}

// Portable fallback rejects static symlinks. These path-based checks cannot
// pin a directory against concurrent replacement as Darwin's openat does.
#[cfg(not(target_os = "macos"))]
pub fn gc_unreferenced_media_files(media_root: &Path, live_hashes: &HashSet<String>) -> usize {
    if !fs::symlink_metadata(media_root).is_ok_and(|m| m.is_dir()) {
        return 0;
    }
    let mut removed = 0;
    for name in ["originals", "previews"] {
        let dir = media_root.join(name);
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|s| collectable_media_name(s, live_hashes))
                && fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file())
                && fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use std::net::Ipv6Addr;
    use tokio::net::TcpListener;

    const FAKE: &str = "198.18.3.165";
    const OTHER: &str = "198.19.4.50";
    const LOCAL: &str = "198.18.0.2";

    fn row(name: &str, addr: &str) -> InterfaceRow {
        InterfaceRow {
            name: name.into(),
            up: true,
            running: true,
            point_to_point: true,
            addr: Some(addr.parse().unwrap()),
            dst: None,
        }
    }

    fn fixture() -> InterfaceSnapshot {
        classify_interfaces([row("utun42", LOCAL)])
    }

    fn records(ips: &[&str]) -> Vec<SocketAddr> {
        ips.iter()
            .map(|ip| SocketAddr::new(ip.parse().unwrap(), 443))
            .collect()
    }

    #[test]
    fn fake_ip_literals_and_ipv6_embeddings_stay_blocked() {
        for literal in [FAKE, OTHER] {
            assert!(validate_public_http_url(&format!("https://{literal}/"))
                .unwrap_err()
                .starts_with("Blocked "));
        }
        for ip in [
            FAKE,
            OTHER,
            "::ffff:198.18.3.165",
            "::198.19.4.50",
            "64:ff9b::198.18.3.165",
            "64:ff9b:1::",
            "64:ff9b:1::198.18.3.165",
            "64:ff9b:1:ffff:ffff:ffff:ffff:ffff",
            "2002:c612:3a5::1",
        ] {
            let host = if ip.contains(':') {
                format!("[{ip}]")
            } else {
                format!("{ip}.")
            };
            for target in [host, records(&[ip])[0].to_string()] {
                assert!(
                    validate_public_http_url(&format!("https://{target}"))
                        .unwrap_err()
                        .starts_with("Blocked "),
                    "{ip}"
                );
            }
            if ip.contains(':') {
                assert!(validate_resolution(
                    &Url::parse("https://news.site/").unwrap(),
                    records(&[ip]),
                    false,
                    true,
                    || panic!(),
                    |_, _| panic!()
                )
                .unwrap_err()
                .starts_with("Blocked "));
            }
        }
    }

    #[test]
    fn fake_ip_requires_public_fqdn_and_macos() {
        for suffix in [
            "localhost",
            "local",
            "invalid",
            "internal",
            "arpa",
            "lan",
            "localdomain",
            "corp",
            "home",
            "intranet",
            "private",
            "test",
            "example",
        ] {
            assert!(!is_eligible_fake_ip_domain(&format!("a.b.{suffix}")));
        }
        for host in [
            "host",
            "a..com",
            "a_.com",
            "a.x",
            "a.12",
            "-a.com",
            "a-.com",
            "A.com",
            ".com",
            &format!("{}.com", "x".repeat(64)),
            &vec!["a".repeat(63); 4].join("."),
        ] {
            assert!(!is_eligible_fake_ip_domain(host));
        }
        for (host, mac) in [
            ("localhost", true),
            ("home.arpa", true),
            ("a.lan", true),
            (FAKE, true),
            ("site.com", false),
        ] {
            let url = Url::parse(&format!("https://{host}")).unwrap();
            assert!(validate_resolution(
                &url,
                records(&[FAKE]),
                false,
                mac,
                || panic!(),
                |_, _| panic!()
            )
            .unwrap_err()
            .starts_with("Blocked "));
        }
        let url = validate_public_http_url("https://新闻.COM./").unwrap();
        let result = validate_resolution(
            &url,
            records(&[FAKE, OTHER]),
            false,
            true,
            || Ok(fixture()),
            |_, p| {
                assert_eq!(p, 443);
                Ok(LOCAL.parse().unwrap())
            },
        )
        .unwrap();
        assert!(result.host.starts_with("xn--"));
        assert_eq!(result.verified_tun.unwrap().name, "utun42");
    }

    #[test]
    fn peer_ips_are_forbidden_but_never_count_as_local_owners() {
        let peer = |name, addr, dst: &str| InterfaceRow {
            dst: Some(dst.parse().unwrap()),
            ..row(name, addr)
        };
        let snapshot = classify_interfaces([
            peer("utun1", LOCAL, OTHER),
            peer("utun2", "198.18.0.3", OTHER),
            peer("ppp0", "10.0.0.1", LOCAL),
        ]);
        assert_eq!(snapshot.qualified_utuns.len(), 2);
        for ip in [OTHER, LOCAL, "198.18.0.3", "10.0.0.1"] {
            assert!(snapshot.forbidden_local_v4.contains(&ip.parse().unwrap()));
        }
    }

    #[test]
    fn independent_process_cannot_reuse_uncommitted_sha() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        const ENV: &str = "KUU_TEST_CHILD_PUBLICATION_DIR";
        let target = |root: &Path| {
            root.join("originals")
                .join(format!("{}.png", "a".repeat(64)))
        };
        if let Some(path) = std::env::var_os(ENV) {
            let root = PathBuf::from(path);
            let mut staged = StagedMedia::new(&root);
            staged.write_temp(target(&root), b"shared").unwrap();
            let probe = fs::File::open(root.join(".media-publish.lock")).unwrap();
            assert!(matches!(
                probe.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
            println!("child saw exclusive publication");
            std::io::stdout().flush().unwrap();
            let guard = staged.publish().unwrap();
            assert_eq!(guard.created, vec![target(&root)]);
            guard.commit();
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut first = StagedMedia::new(tmp.path());
        first.write_temp(target(tmp.path()), b"shared").unwrap();
        let guard = first.publish().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "media::tests::independent_process_cannot_reuse_uncommitted_sha",
                "--nocapture",
            ])
            .env(ENV, tmp.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("child saw exclusive publication") {
            line.clear();
            assert!(
                reader.read_line(&mut line).unwrap() > 0,
                "child failed to observe lock"
            );
        }
        assert!(target(tmp.path()).is_file());
        drop(guard); // roll back A while B contends for the same SHA
        assert!(child.wait().unwrap().success());
        assert_eq!(fs::read(target(tmp.path())).unwrap(), b"shared");
    }

    #[test]
    fn unsupported_hardlink_renames_synced_temp_and_preserves_complete_target() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("originals/test.png");
        let stage = || {
            let mut staged = StagedMedia::new(tmp.path());
            staged.write_temp(target.clone(), b"new").unwrap();
            staged
        };
        let unsupported = |_: &Path, _: &Path| Err(std::io::ErrorKind::Unsupported.into());
        let staged = stage();
        let guard = staged.publish_with(unsupported).unwrap();
        assert!(!staged.files[0].temp.exists());
        assert_eq!(fs::read(&target).unwrap(), b"new");
        drop(guard);
        assert!(!target.exists());
        stage().publish_with(unsupported).unwrap().commit();
        let reuse = stage();
        drop(reuse.publish_with(unsupported).unwrap());
        assert!(reuse.files[0].temp.is_file());
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    #[test]
    fn damaged_sha_and_preview_are_atomically_repaired_even_on_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        for fallback in [false, true] {
            for bytes in [b"complete original".as_slice(), b"finished preview"] {
                let folder = if bytes.starts_with(b"complete") {
                    "originals"
                } else {
                    "previews"
                };
                let sha = hex::encode(Sha256::digest(bytes));
                let target = tmp.path().join(folder).join(format!("{sha}.png"));
                for corrupt in [
                    vec![],
                    bytes[..bytes.len() / 2].to_vec(),
                    vec![0; bytes.len()],
                ] {
                    let mut staged = StagedMedia::new(tmp.path());
                    staged.write_temp(target.clone(), bytes).unwrap();
                    fs::write(&target, &corrupt).unwrap();
                    let mut old = fs::File::open(&target).unwrap();
                    let guard = if fallback {
                        staged.publish_with(|_, _| Err(std::io::ErrorKind::Unsupported.into()))
                    } else {
                        staged.publish()
                    }
                    .unwrap();
                    assert!(guard.created.is_empty());
                    drop(guard);
                    let mut still_old = Vec::new();
                    std::io::Read::read_to_end(&mut old, &mut still_old).unwrap();
                    assert_eq!(still_old, corrupt);
                    assert_eq!(hex::encode(Sha256::digest(fs::read(&target).unwrap())), sha);
                    let mut reuse = StagedMedia::new(tmp.path());
                    reuse.write_temp(target.clone(), bytes).unwrap();
                    reuse.publish().unwrap().commit();
                    assert!(reuse.files[0].temp.is_file());
                }
            }
        }
    }

    #[test]
    fn exclusive_startup_gc_only_removes_canonical_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("media/originals");
        fs::create_dir_all(&dir).unwrap();
        let known = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let unknown = dir.join(".not-ours.tmp");
        let unknown_ext = dir.join(format!("{}.bak", "a".repeat(64)));
        for file in [&known, &unknown, &unknown_ext] {
            fs::write(file, b"keep").unwrap();
        }
        let db = Database::open(tmp.path()).unwrap();
        assert!(!known.exists() && unknown.exists() && unknown_ext.exists());
        fs::write(&known, b"in flight").unwrap();
        let _second = Database::open(tmp.path()).unwrap();
        assert!(known.exists());
        drop(db);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_gc_stays_on_pinned_directory_after_symlink_swap() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        let dir = root.join("originals");
        let moved = root.join("moved");
        let external = tmp.path().join("external");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&external).unwrap();
        let name = format!(".{}.tmp", uuid::Uuid::new_v4());
        fs::write(dir.join(&name), b"remove").unwrap();
        fs::write(external.join(&name), b"keep").unwrap();
        let removed = gc_pinned_directories(&root, &HashSet::new(), || {
            fs::rename(&dir, &moved).unwrap();
            symlink(&external, &dir).unwrap();
        });
        assert_eq!(removed, 1);
        assert!(!moved.join(&name).exists());
        assert_eq!(fs::read(external.join(&name)).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn cached_media_rejects_file_and_directory_links() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let originals = root.join("originals");
        fs::create_dir(&originals).unwrap();
        let hash = "a".repeat(64);
        let name = format!("{hash}.jpg");
        let path = originals.join(&name);
        fs::write(&path, b"abc").unwrap();
        let read = || read_cached_media_bytes(root, "original", &hash);
        assert_eq!(read().unwrap().0, b"abc");
        fs::rename(&path, root.join(&name)).unwrap();
        symlink(root.join(&name), &path).unwrap();
        assert!(read().is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&originals).unwrap();
        symlink(root, &originals).unwrap();
        assert!(read().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn startup_gc_does_not_follow_temp_or_directory_symlinks() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("media");
        fs::create_dir_all(root.join("originals")).unwrap();
        let outside = tmp.path().join("external");
        fs::create_dir(&outside).unwrap();
        let file = outside.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        fs::write(&file, b"keep").unwrap();
        let link = root
            .join("originals")
            .join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        symlink(&file, &link).unwrap();
        symlink(&outside, root.join("previews")).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&root, &alias).unwrap();
        let live = root
            .join("originals")
            .join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        fs::write(&live, b"keep").unwrap();
        assert_eq!(gc_unreferenced_media_files(&alias, &HashSet::new()), 0);
        assert!(live.is_file());
        let _db = Database::open(tmp.path()).unwrap();
        assert!(!live.exists());
        assert!(link.is_symlink() && root.join("previews").is_symlink());
        assert_eq!(fs::read(file).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn family_fallback_excludes_builder_status_redirect_and_decode_errors() {
        let bad = reqwest::Client::new().get("http://[").build().unwrap_err();
        assert!(bad.is_builder() && !retryable_transport_error(&bad));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route(
                        "/loop",
                        get(|| async { axum::response::Redirect::temporary("/loop") }),
                    )
                    .route("/bad", get(|| async { (StatusCode::BAD_REQUEST, "bad") })),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::limited(1))
            .build()
            .unwrap();
        let error = client.get(format!("{base}/loop")).send().await.unwrap_err();
        assert!(error.is_redirect() && !retryable_transport_error(&error));
        let resp = client.get(format!("{base}/bad")).send().await.unwrap();
        let status = resp.error_for_status_ref().unwrap_err();
        assert!(!retryable_transport_error(&status));
        let err = resp.json::<serde_json::Value>().await.unwrap_err();
        assert!(err.is_decode() && !retryable_transport_error(&err));
    }

    #[test]
    fn interface_qualification_needs_all_flags_and_unique_owner_in_any_order() {
        for name in ["en0", "utun", "utun０", "utun1a", "utun-1", "xutun42"] {
            assert!(classify_interfaces([row(name, LOCAL)])
                .qualified_utuns
                .is_empty());
        }
        for mask in 0..7 {
            let mut r = row("utun1", LOCAL);
            r.up = mask & 1 != 0;
            r.running = mask & 2 != 0;
            r.point_to_point = mask & 4 != 0;
            assert!(classify_interfaces([r]).qualified_utuns.is_empty());
        }
        for reverse in [true, false] {
            let mut rows = [
                row("utun1", LOCAL),
                InterfaceRow {
                    point_to_point: false,
                    ..row("en0", LOCAL)
                },
            ];
            if reverse {
                rows.reverse();
            }
            let snapshot = classify_interfaces(rows);
            assert!(snapshot.qualified_utuns.is_empty());
            assert!(snapshot
                .forbidden_local_v4
                .contains(&LOCAL.parse().unwrap()));
        }
        assert_eq!(
            classify_interfaces([row("utun1", LOCAL), row("utun1", LOCAL)])
                .qualified_utuns
                .len(),
            1
        );
    }

    #[test]
    fn batch_static_blocks_precede_probes_and_public_skips_both() {
        let url = Url::parse("https://news.site/").unwrap();
        let v6 = "2606:4700:4700::1111";
        let check = |ips: &[&str]| {
            validate_resolution(
                &url,
                records(ips),
                false,
                true,
                || panic!(),
                |_, _| panic!(),
            )
        };
        for ip in [
            "198.18.0.0",
            "198.18.0.1",
            "198.19.255.255",
            "8.8.8.8",
            v6,
            "127.0.0.1",
            "10.0.0.1",
            "100.64.1.2",
            "169.254.1.2",
            "fc00::1",
            "::ffff:198.18.3.165",
        ] {
            let err = check(&[FAKE, ip]).unwrap_err();
            assert!(is_permanent_media_error(&err));
            if ip == "127.0.0.1" {
                assert!(err.starts_with("Blocked non-public IP"));
            }
        }
        assert!(check(&["8.8.8.8", v6]).unwrap().verified_tun.is_none());
        for ip in [LOCAL, OTHER] {
            let snapshot = classify_interfaces([
                InterfaceRow {
                    point_to_point: false,
                    ..row("en0", LOCAL)
                },
                InterfaceRow {
                    dst: Some(OTHER.parse().unwrap()),
                    addr: None,
                    ..row("ppp0", "10.0.0.2")
                },
            ]);
            assert!(validate_resolution(
                &url,
                records(&[FAKE, ip]),
                false,
                true,
                || Ok(snapshot),
                |_, _| panic!()
            )
            .unwrap_err()
            .starts_with("Blocked "));
        }
    }

    #[test]
    fn unavailable_tun_and_split_sources_are_retryable() {
        let url = Url::parse("https://news.site/").unwrap();
        let addrs = records(&[FAKE, OTHER]);
        let second = "198.19.0.5";
        for case in 0..5 {
            let result = validate_resolution(
                &url,
                addrs.clone(),
                false,
                true,
                || match case {
                    0 => Err("getifaddrs".into()),
                    1 => Ok(InterfaceSnapshot::default()),
                    _ => Ok(classify_interfaces([
                        row("utun1", LOCAL),
                        row("utun2", second),
                    ])),
                },
                |ip, _| match case {
                    2 => Err("no route".into()),
                    3 => Ok(Ipv4Addr::LOCALHOST),
                    4 => Ok(if ip == FAKE.parse::<Ipv4Addr>().unwrap() {
                        LOCAL
                    } else {
                        second
                    }
                    .parse()
                    .unwrap()),
                    _ => panic!(),
                },
            );
            assert!(!is_permanent_media_error(&result.unwrap_err()));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn getifaddrs_smoke() {
        let snapshot = interface_snapshot().expect("Darwin getifaddrs snapshot");
        assert!(snapshot.forbidden_local_v4.contains(&Ipv4Addr::LOCALHOST));
    }

    #[tokio::test]
    async fn dns_override_miss_never_resolves_localhost() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(RejectFallbackDnsResolver))
            .resolve("other.site", listener.local_addr().unwrap())
            .build()
            .unwrap();
        let err = client
            .get(format!(
                "http://localhost:{}/",
                listener.local_addr().unwrap().port()
            ))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("DNS override miss"), "{err:?}");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn binding_failures_never_retry_unbound() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://news.site:{}/", addr.port())).unwrap();
        for (name, ip) in [("utun99999999999", "127.0.0.1"), ("lo0", "192.0.2.77")] {
            let res = ValidatedResolution {
                host: "news.site".into(),
                addrs: vec![addr],
                verified_tun: Some(QualifiedUtun {
                    name: name.into(),
                    local_ip: ip.parse().unwrap(),
                }),
            };
            assert!(send_validated(
                &url,
                HeaderMap::new(),
                res,
                tokio::time::Instant::now() + Duration::from_secs(1)
            )
            .await
            .is_err());
            assert!(
                tokio::time::timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn dual_stack_fallback_only_on_transport_or_header_timeout() {
        for status in [None, Some(0), Some(404), Some(503)] {
            let v4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = v4.local_addr().unwrap();
            let v6 = TcpListener::bind(("::1", addr.port())).await.unwrap();
            let url = Url::parse(&format!("http://news.site:{}/", addr.port())).unwrap();
            let resolution = ValidatedResolution {
                host: "news.site".into(),
                addrs: vec![addr, v6.local_addr().unwrap()],
                verified_tun: None,
            };
            let received_v4 = Arc::new(AtomicUsize::new(0));
            if let Some(code) = status {
                let received = received_v4.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let (mut socket, _) = v4.accept().await.unwrap();
                    let bytes = socket.read(&mut [0; 1024]).await.unwrap();
                    received.store(bytes, Ordering::SeqCst);
                    if code == 0 {
                        tokio::time::sleep(Duration::from_secs(4)).await;
                    } else {
                        socket
                            .write_all(
                                format!("HTTP/1.1 {code} Error\r\nContent-Length: 0\r\n\r\n")
                                    .as_bytes(),
                            )
                            .await
                            .unwrap();
                    }
                });
            } else {
                drop(v4);
            }
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            tokio::spawn(async move {
                let _ = axum::serve(
                    v6,
                    Router::new().route(
                        "/",
                        get(move || async move {
                            counter.fetch_add(1, Ordering::SeqCst);
                            "ok"
                        }),
                    ),
                )
                .await;
            });
            let response = send_validated(
                &url,
                HeaderMap::new(),
                resolution,
                tokio::time::Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap();
            assert_eq!(received_v4.load(Ordering::SeqCst) > 0, status.is_some());
            let fallback = status.unwrap_or(0) == 0;
            assert_eq!(
                response.status().as_u16(),
                if fallback { 200 } else { status.unwrap() }
            );
            assert_eq!(hits.load(Ordering::SeqCst), usize::from(fallback));
        }
    }

    #[tokio::test]
    async fn redirects_revalidate_tun_public_and_forbidden_hops() {
        for (from, to) in [(FAKE, "8.8.8.8"), ("8.8.8.8", FAKE), (FAKE, "127.0.0.1")] {
            let mut hops = 0;
            let result = fetch_with_hops(
                "https://first.site/",
                SafeHttpOptions::default(),
                false,
                |url, _, _| {
                    hops += 1;
                    let first = hops == 1;
                    async move {
                        let ip = if first { from } else { to };
                        assert_eq!(
                            url.host_str(),
                            Some(if first { "first.site" } else { "second.site" })
                        );
                        let res = validate_resolution(
                            &url,
                            records(&[ip]),
                            false,
                            true,
                            || Ok(fixture()),
                            |_, _| Ok(LOCAL.parse().unwrap()),
                        )?;
                        assert_eq!(res.verified_tun.is_some(), ip == FAKE);
                        let mut response = axum::http::Response::builder();
                        if first {
                            response = response
                                .status(302)
                                .header("location", "https://second.site/");
                        }
                        Ok(response.body("hello").unwrap().into())
                    }
                },
            )
            .await;
            assert_eq!(hops, 2);
            if to == "127.0.0.1" {
                assert!(result.unwrap_err().starts_with("Blocked "));
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn blocks_ssrf_private_and_loopback_ips() {
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))));
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))); // TEST-NET-1 doc
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)))); // multicast
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)))); // unspecified
        assert!(is_forbidden_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_forbidden_ip(IpAddr::V6("fc00::1".parse().unwrap()))); // ULA
        assert!(is_forbidden_ip(IpAddr::V6("fe80::1".parse().unwrap()))); // link-local
        assert!(is_forbidden_ip(IpAddr::V6("2001:db8::1".parse().unwrap()))); // documentation
        assert!(is_forbidden_ip(IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()))); // v4-mapped
        assert!(!is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
    }

    #[test]
    fn rejects_embedded_credentials_trailing_dot_private_hosts_and_oversized_urls() {
        assert!(validate_public_http_url("https://user:pass@example.com/feed.xml").is_err());
        assert!(validate_public_http_url("https://user@example.com/feed.xml").is_err());
        assert!(validate_public_http_url("http://localhost./feed.xml").is_err());
        assert!(validate_public_http_url("http://sub.localhost./feed.xml").is_err());
        assert!(validate_public_http_url("http://printer.local./feed.xml").is_err());
        assert!(validate_public_http_url("http://127.0.0.1./feed.xml").is_err());
        assert!(validate_public_http_url("http://10.0.0.1/feed.xml").is_err());
        assert!(validate_public_http_url("http://[fc00::1]/feed.xml").is_err());
        assert!(validate_public_http_url("javascript:alert(1)").is_err());
        assert!(validate_public_http_url("file:///etc/passwd").is_err());

        let too_long = format!("https://example.com/{}", "a".repeat(MAX_URL_BYTES));
        assert!(validate_public_http_url(&too_long).is_err());

        // Public host with single trailing dot normalizes cleanly
        let norm = validate_public_http_url("https://example.com./rss.xml").unwrap();
        assert_eq!(norm.host_str(), Some("example.com"));
    }

    #[test]
    fn never_leaks_article_url_as_referer() {
        let generic = Url::parse("https://cdn.example.com/photo.png").unwrap();
        assert_eq!(fixed_referer_for_cdn(&generic), None);

        let wechat = Url::parse("https://mmbiz.qpic.cn/mmbiz_png/abc/640").unwrap();
        assert_eq!(fixed_referer_for_cdn(&wechat), Some("https://mp.weixin.qq.com/"));
    }

    #[test]
    fn validates_sha256_strictly_against_traversal() {
        assert!(!is_valid_sha256_hex("../etc/passwd"));
        assert!(!is_valid_sha256_hex("ABCD"));
        assert!(is_valid_sha256_hex(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
    }

    #[test]
    fn strips_metadata_and_bounds_tall_preview_dimensions() {
        let tmp = tempfile::tempdir().unwrap();
        let img = DynamicImage::ImageRgb8(image::RgbImage::new(1200, 4000));
        let mut raw = Cursor::new(Vec::new());
        img.write_to(&mut raw, ImageFormat::Png).unwrap();

        let stored =
            sanitize_and_store_image(tmp.path(), &raw.into_inner(), "https://example.com/tall.png")
                .unwrap();
        assert!(stored.preview_rel_path.starts_with("previews/"));
        let (preview_bytes, mime) =
            read_cached_media_bytes(tmp.path(), "preview", &stored.sha256).unwrap();
        assert_eq!(mime, "image/jpeg");
        let prev_dim = image::ImageReader::new(Cursor::new(&preview_bytes))
            .with_guessed_format()
            .unwrap()
            .into_dimensions()
            .unwrap();
        assert!(prev_dim.0 <= PREVIEW_MAX_WIDTH);
        assert!(prev_dim.1 <= PREVIEW_MAX_HEIGHT);
    }

    #[tokio::test]
    async fn handles_304_not_modified_before_redirect_and_enforces_5mib_decompressed_limit() {
        use axum::http::HeaderMap as AxumHeaders;
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;

        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_app = Router::new().route(
            "/cross-target",
            get(|headers: AxumHeaders| async move {
                // Cross-origin redirect MUST strip If-None-Match and If-Modified-Since!
                let leaked_inm = headers.contains_key("if-none-match");
                let leaked_ims = headers.contains_key("if-modified-since");
                if leaked_inm || leaked_ims {
                    (StatusCode::BAD_REQUEST, "leaked conditional headers").into_response()
                } else {
                    (StatusCode::OK, "clean-cross-origin").into_response()
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(target_listener, target_app).await;
        });

        let redirect_target_url = format!("http://{target_addr}/cross-target");
        let app = Router::new()
            .route(
                "/not-modified",
                get(|| async {
                    (
                        StatusCode::NOT_MODIFIED,
                        [
                            ("etag", "\"v2\""),
                            ("last-modified", "Sun, 27 Dec 2026 00:00:00 GMT"),
                        ],
                    )
                        .into_response()
                }),
            )
            .route(
                "/oversized",
                get(|| async {
                    let body = vec![b'x'; MAX_HTTP_BODY_BYTES + 1024];
                    (StatusCode::OK, [("content-type", "text/plain")], body).into_response()
                }),
            )
            .route(
                "/gzip-bomb",
                get(|| async {
                    // Compresses > 5 MiB of 'A' into a tiny ~6 KiB gzip body!
                    // Verifies streaming limit counts DECOMPRESSED bytes, not wire bytes.
                    let raw = vec![b'A'; MAX_HTTP_BODY_BYTES + 64 * 1024];
                    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
                    enc.write_all(&raw).unwrap();
                    let gz_bytes = enc.finish().unwrap();
                    assert!(gz_bytes.len() < 32 * 1024);
                    (
                        StatusCode::OK,
                        [
                            ("content-type", "application/xml"),
                            ("content-encoding", "gzip"),
                        ],
                        gz_bytes,
                    )
                        .into_response()
                }),
            )
            .route(
                "/cross-redirect",
                get(move || {
                    let loc = redirect_target_url.clone();
                    async move { (StatusCode::FOUND, [("location", loc)]).into_response() }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. 304 Not Modified MUST NOT be treated as a redirect missing Location!
        let resp_304 = fetch_http_bytes_allow_loopback_for_test(
            &format!("http://{addr}/not-modified"),
            SafeHttpOptions {
                if_none_match: Some("\"v1\"".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        match resp_304 {
            SafeHttpResponse::NotModified {
                etag,
                last_modified,
            } => {
                assert_eq!(etag.as_deref(), Some("\"v2\""));
                assert_eq!(
                    last_modified.as_deref(),
                    Some("Sun, 27 Dec 2026 00:00:00 GMT")
                );
            }
            SafeHttpResponse::Ok { .. } => panic!("Expected NotModified for HTTP 304"),
        }

        // 2. Uncompressed > 5 MiB payload is rejected
        let over = fetch_http_bytes_allow_loopback_for_test(
            &format!("http://{addr}/oversized"),
            SafeHttpOptions::default(),
        )
        .await;
        assert!(over.is_err(), "Expected >5 MiB payload to be rejected");

        // 3. Real gzip bomb (wire < 32 KiB, decompressed > 5 MiB) MUST be rejected during streaming!
        let gz_over = fetch_http_bytes_allow_loopback_for_test(
            &format!("http://{addr}/gzip-bomb"),
            SafeHttpOptions::default(),
        )
        .await;
        assert!(
            gz_over.is_err(),
            "Expected gzip response decompressing > 5 MiB to be rejected"
        );

        // 4. Cross-origin redirect strips If-None-Match & If-Modified-Since
        let redirected = fetch_http_bytes_allow_loopback_for_test(
            &format!("http://{addr}/cross-redirect"),
            SafeHttpOptions {
                if_none_match: Some("\"secret-etag\"".to_string()),
                if_modified_since: Some("Sun, 27 Dec 2026 00:00:00 GMT".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        match redirected {
            SafeHttpResponse::Ok { bytes, .. } => {
                assert_eq!(bytes, b"clean-cross-origin");
            }
            SafeHttpResponse::NotModified { .. } => panic!("Expected 200 OK after redirect"),
        }

        // 5. Unconditional request receiving rogue HTTP 304 MUST be rejected as an error!
        let rogue_304 = fetch_http_bytes_allow_loopback_for_test(
            &format!("http://{addr}/not-modified"),
            SafeHttpOptions::default(),
        )
        .await;
        assert!(
            rogue_304.is_err(),
            "HTTP 304 without conditional request headers must be rejected"
        );

        // 6. Cross-origin redirect where conditional_target_url matches the redirected target
        //    sends conditional headers ONLY on the matching target hop!
        let target_listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr2 = target_listener2.local_addr().unwrap();
        let target_app2 = Router::new().route(
            "/bound-feed",
            get(|headers: AxumHeaders| async move {
                if headers
                    .get("if-none-match")
                    .and_then(|v| v.to_str().ok())
                    == Some("\"bound-v1\"")
                {
                    (StatusCode::NOT_MODIFIED, [("etag", "\"bound-v1\"")]).into_response()
                } else {
                    (StatusCode::OK, "unexpected-200").into_response()
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(target_listener2, target_app2).await;
        });

        let bound_target_url = format!("http://{target_addr2}/bound-feed");
        let hop0_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hop0_addr = hop0_listener.local_addr().unwrap();
        let loc_for_hop0 = bound_target_url.clone();
        let hop0_app = Router::new().route(
            "/entry",
            get(move |headers: AxumHeaders| {
                let loc = loc_for_hop0.clone();
                async move {
                    // Hop 0 MUST NOT receive conditional headers bound to target_addr2!
                    if headers.contains_key("if-none-match") {
                        (StatusCode::BAD_REQUEST, "leaked etag to hop0").into_response()
                    } else {
                        (StatusCode::MOVED_PERMANENTLY, [("location", loc)]).into_response()
                    }
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(hop0_listener, hop0_app).await;
        });

        let bound_304 = fetch_http_bytes_allow_loopback_for_test(
            &format!("http://{hop0_addr}/entry"),
            SafeHttpOptions {
                if_none_match: Some("\"bound-v1\"".to_string()),
                conditional_target_url: Some(bound_target_url),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(matches!(bound_304, SafeHttpResponse::NotModified { .. }));

        // 7. Production fetch_http_bytes_ssrf_safe MUST reject loopback 127.0.0.1!
        let blocked = fetch_http_bytes_ssrf_safe(
            &format!("http://{addr}/not-modified"),
            SafeHttpOptions::default(),
        )
        .await;
        assert!(blocked.is_err(), "Production SSRF guard must block 127.0.0.1");
    }

    #[test]
    fn strips_real_jpeg_exif_app1_metadata_from_original_and_preview_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        // 1600x900 > PREVIEW_MAX_WIDTH (1400) so BOTH originals/ and previews/ files are written!
        let img = DynamicImage::ImageRgb8(image::RgbImage::new(1600, 900));
        let mut clean_jpeg = Cursor::new(Vec::new());
        img.write_to(&mut clean_jpeg, ImageFormat::Jpeg).unwrap();
        let clean_bytes = clean_jpeg.into_inner();
        assert_eq!(&clean_bytes[..2], &[0xFF, 0xD8]);

        // Inject a genuine JPEG APP1 (0xFF 0xE1) EXIF segment containing sensitive GPS/Camera strings
        let exif_marker = b"SECRET_GPS_CAMERA_EXIF_2026_KUU";
        let mut app1_payload = b"Exif\0\0MM\0*\0\0\0\x08\0\0".to_vec();
        app1_payload.extend_from_slice(exif_marker);
        let seg_len = (app1_payload.len() + 2) as u16;

        let mut jpeg_with_exif = Vec::with_capacity(clean_bytes.len() + app1_payload.len() + 4);
        jpeg_with_exif.extend_from_slice(&clean_bytes[..2]); // SOI
        jpeg_with_exif.push(0xFF);
        jpeg_with_exif.push(0xE1); // APP1 EXIF marker
        jpeg_with_exif.extend_from_slice(&seg_len.to_be_bytes());
        jpeg_with_exif.extend_from_slice(&app1_payload);
        jpeg_with_exif.extend_from_slice(&clean_bytes[2..]);

        assert!(
            jpeg_with_exif
                .windows(exif_marker.len())
                .any(|w| w == exif_marker),
            "Input JPEG fixture must actually contain EXIF marker bytes"
        );

        let stored = sanitize_and_store_image(
            tmp.path(),
            &jpeg_with_exif,
            "https://example.com/photo-with-exif.jpg",
        )
        .unwrap();
        assert!(stored.original_rel_path.starts_with("originals/"));
        assert!(stored.preview_rel_path.starts_with("previews/"));

        let orig_disk = fs::read(tmp.path().join(&stored.original_rel_path)).unwrap();
        let prev_disk = fs::read(tmp.path().join(&stored.preview_rel_path)).unwrap();
        assert!(
            !orig_disk.windows(exif_marker.len()).any(|w| w == exif_marker),
            "Original cached JPEG must NOT contain EXIF payload"
        );
        assert!(
            !prev_disk.windows(exif_marker.len()).any(|w| w == exif_marker),
            "Preview cached JPEG must NOT contain EXIF payload"
        );
        assert!(
            !orig_disk.windows(4).any(|w| w == b"Exif"),
            "Original cached JPEG must NOT contain Exif APP1 header"
        );
        assert!(
            !prev_disk.windows(4).any(|w| w == b"Exif"),
            "Preview cached JPEG must NOT contain Exif APP1 header"
        );
    }

    #[test]
    fn address_family_attempts_prefer_ipv4_then_fallback_to_ipv6() {
        let v6_a: SocketAddr = "[2606:4700:3030::6815:1001]:443".parse().unwrap();
        let v6_b: SocketAddr = "[2606:4700:3030::6815:2001]:443".parse().unwrap();
        let v4_a: SocketAddr = "104.21.32.1:443".parse().unwrap();
        let v4_b: SocketAddr = "104.21.16.1:443".parse().unwrap();

        // macOS lookup_host often returns IPv6 ahead of IPv4; dual-stack must try IPv4 first then IPv6.
        let dual = build_address_family_attempts(&[v6_a, v6_b, v4_a, v4_b]);
        assert_eq!(dual.len(), 2);
        assert_eq!(dual[0], vec![v4_a, v4_b]);
        assert_eq!(dual[1], vec![v6_a, v6_b]);

        // IPv4-only -> single group
        let only_v4 = build_address_family_attempts(&[v4_a]);
        assert_eq!(only_v4, vec![vec![v4_a]]);

        // IPv6-only -> single group
        let only_v6 = build_address_family_attempts(&[v6_a]);
        assert_eq!(only_v6, vec![vec![v6_a]]);
    }

    #[test]
    fn rejects_invalid_tld_and_stores_content_addressed_inline_image() {
        assert!(validate_public_http_url("https://kuu-inline.invalid/sha256/abc").is_err());
        assert!(validate_public_http_url("https://invalid/test").is_err());
        assert!(is_kuu_inline_url("https://kuu-inline.invalid/sha256/abc"));
        assert!(!is_kuu_inline_url("https://example.com/a.png"));

        let filtered = sanitize_image_candidate_urls(
            &[
                "https://kuu-inline.invalid/sha256/abc".to_string(),
                "https://example.com/ok.png".to_string(),
            ],
            10,
        );
        assert_eq!(filtered, vec!["https://example.com/ok.png".to_string()]);

        let tmp = tempfile::tempdir().unwrap();
        let img = DynamicImage::ImageRgb8(image::RgbImage::new(32, 24));
        let mut png_buf = Cursor::new(Vec::new());
        img.write_to(&mut png_buf, ImageFormat::Png).unwrap();
        let stored = sanitize_and_store_inline_image(tmp.path(), &png_buf.into_inner()).unwrap();
        assert_eq!(
            stored.original_url,
            format!("https://{KUU_INLINE_MEDIA_HOST}/sha256/{}", stored.sha256)
        );
        assert!(tmp.path().join(&stored.original_rel_path).exists());

        // SVG payloads must be strictly rejected by raster magic-byte check
        let svg_err =
            sanitize_and_store_inline_image(tmp.path(), b"<svg><script>alert(1)</script></svg>");
        assert!(svg_err.is_err());
    }
}

#[test]
fn old_media_guard_never_releases_the_restored_key() {
    let key = |g| ("id".into(), 1, g, "url".into());
    let pending = Arc::new(Mutex::new(HashSet::from([key(0), key(1)])));
    let guard = InFlightJobGuard {
        in_flight: pending.clone(),
        active_jobs: Arc::new(AtomicUsize::new(1)),
        idle_notify: Arc::new(Notify::new()),
        article_id: "id".into(),
        expected_content_revision: 1,
        expected_trash_generation: 0,
        remaining_urls: vec!["url".into()],
    };
    drop(guard);
    assert_eq!(*pending.lock().unwrap(), HashSet::from([key(1)]));
}
