use crate::db::{Database, MediaDownloadEligibility};
use crate::models::{ArticleEventPayload, EVENT_ARTICLE_MEDIA_READY};
use image::{DynamicImage, GenericImageView, ImageFormat};
use rand::RngCore;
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
    ManualFeed { feed_id: String },
    AutoRss { feed_id: Option<String> },
}

#[derive(Debug, Clone)]
pub struct ImageJob {
    pub article_id: String,
    pub expected_content_revision: i64,
    pub urls: Vec<String>,
    pub kind: MediaJobKind,
}

type InFlightKey = (String, i64, String);

/// Shared URL sanitization, deduplication, and capping for image candidates
/// (clip cap = 60, RSS cap = 30) so immediate download queues and `article_pending_media`
/// always operate on the exact same validated URL list.
pub fn sanitize_image_candidate_urls(urls: &[String], max_count: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in urls {
        if out.len() >= max_count {
            break;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_URL_BYTES {
            continue;
        }
        let Ok(parsed) = Url::parse(trimmed) else {
            continue;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            continue;
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            continue;
        }
        if parsed.host_str().is_none() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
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
    remaining_urls: Vec<String>,
}

impl InFlightJobGuard {
    fn release_url(&mut self, url: &str) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&(
                self.article_id.clone(),
                self.expected_content_revision,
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
                guard.remove(&(self.article_id.clone(), self.expected_content_revision, url));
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

impl MediaCacheQueue {
    pub fn new(db: Database, app_handle: Option<AppHandle>) -> Self {
        Self::spawn_inner(db, app_handle, false)
    }

    #[cfg(test)]
    pub(crate) fn new_allow_loopback_for_test(
        db: Database,
        app_handle: Option<AppHandle>,
    ) -> Self {
        Self::spawn_inner(db, app_handle, true)
    }

    fn spawn_inner(
        db: Database,
        app_handle: Option<AppHandle>,
        allow_loopback_for_test: bool,
    ) -> Self {
        let (clip_tx, mut clip_rx) =
            tokio_mpsc::channel::<InternalImageJob>(CLIP_QUEUE_CAPACITY);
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
                let handle_clone = app_handle.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    process_image_job(db_clone, handle_clone, internal_job, allow_loopback_for_test)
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
                if !seen_in_call.insert(url.clone()) {
                    continue;
                }
                let key = (
                    job.article_id.clone(),
                    job.expected_content_revision,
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
            remaining_urls: newly_reserved.clone(),
        };
        let internal = InternalImageJob {
            job: ImageJob {
                article_id: job.article_id,
                expected_content_revision: job.expected_content_revision,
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
    app_handle: Option<AppHandle>,
    mut internal_job: InternalImageJob,
    allow_loopback_for_test: bool,
) {
    let media_root = db.media_root().to_path_buf();
    let article_id = internal_job.job.article_id.clone();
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

        let download_res =
            download_and_cache_image_inner(media_root.clone(), url.clone(), allow_loopback_for_test)
                .await;
        match download_res {
            Ok(cached) => match db
                .attach_media_to_article(article_id.clone(), expected_rev, cached)
                .await
            {
                Ok(true) => {
                    cached_any = true;
                }
                Ok(false) => {
                    // Article was deleted or content_revision changed; abort stale job immediately
                    // (`InFlightJobGuard::drop` releases all remaining keys cleanly).
                    break;
                }
                Err(db_err) => {
                    let _ = db
                        .record_pending_media_failure(
                            article_id.clone(),
                            expected_rev,
                            url.clone(),
                            db_err,
                            false,
                        )
                        .await;
                }
            },
            Err(err_msg) => {
                let permanent = is_permanent_media_error(&err_msg);
                let _ = db
                    .record_pending_media_failure(
                        article_id.clone(),
                        expected_rev,
                        url.clone(),
                        err_msg,
                        permanent,
                    )
                    .await;
            }
        }
        internal_job.guard.release_url(&url);
    }

    if cached_any {
        if let Some(ref handle) = app_handle {
            let _ = handle.emit(
                EVENT_ARTICLE_MEDIA_READY,
                ArticleEventPayload { article_id },
            );
        }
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
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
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
            // NAT64 well-known prefix 64:ff9b::/96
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

async fn resolve_and_validate_url(
    url: &Url,
    allow_loopback_for_test: bool,
) -> Result<(String, Vec<SocketAddr>), String> {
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

    if addrs.is_empty() {
        return Err(format!("No DNS records for host {host}"));
    }

    for addr in &addrs {
        if allow_loopback_for_test && addr.ip().is_loopback() {
            continue;
        }
        if is_forbidden_ip(addr.ip()) {
            return Err(format!("Blocked non-public IP {} for host {host}", addr.ip()));
        }
    }

    Ok((lookup_target.to_string(), addrs))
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

async fn fetch_http_bytes_inner(
    raw_url: &str,
    opts: SafeHttpOptions,
    allow_loopback_for_test: bool,
) -> Result<SafeHttpResponse, String> {
    let max_bytes = if opts.max_bytes == 0 {
        MAX_HTTP_BODY_BYTES
    } else {
        opts.max_bytes.min(MAX_HTTP_BODY_BYTES)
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
        let (resolve_host, addrs) =
            resolve_and_validate_url(&current, allow_loopback_for_test).await?;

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

        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TOTAL_FETCH_TIMEOUT)
            .resolve_to_addrs(&resolve_host, &addrs)
            .default_headers(headers)
            .build()
            .map_err(|e| format!("HTTP client build error: {e}"))?;

        let mut resp = client
            .get(current.clone())
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;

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

/// Atomically writes content-addressed media bytes via a same-directory exclusive temp file
/// (`create_new` + `write_all` + `sync_all` + `hard_link`/`rename`), preventing concurrent
/// workers or readers from ever observing half-written files.
fn write_file_atomic_exclusive(target_path: &Path, bytes: &[u8]) -> Result<(), String> {
    if target_path.exists() {
        return Ok(());
    }
    let parent = target_path
        .parent()
        .ok_or_else(|| "Media target path missing parent directory".to_string())?;
    let file_name = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("media");

    let mut rand_bytes = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut rand_bytes);
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", hex::encode(rand_bytes)));

    let mut tmp_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)
        .map_err(|e| format!("Create temp media file failed: {e}"))?;
    if let Err(e) = tmp_file.write_all(bytes).and_then(|()| tmp_file.sync_all()) {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Write/sync temp media file failed: {e}"));
    }
    drop(tmp_file);

    match fs::hard_link(&tmp_path, target_path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        }
        Err(_) => {
            // Fallback to atomic POSIX rename if hard_link is unsupported by filesystem
            match fs::rename(&tmp_path, target_path) {
                Ok(()) => Ok(()),
                Err(rename_err) => {
                    let _ = fs::remove_file(&tmp_path);
                    if target_path.exists() {
                        Ok(())
                    } else {
                        Err(format!("Publish media file failed: {rename_err}"))
                    }
                }
            }
        }
    }
}

/// Decodes raw bytes with pixel-budget guard, strips ALL EXIF/XMP/IPTC metadata via clean re-encode,
/// and creates a width+height bounded preview (also capped <= 5 MiB).
pub fn sanitize_and_store_image(
    media_root: &Path,
    raw_bytes: &[u8],
    original_url: &str,
) -> Result<CachedMedia, String> {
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

    let decoded = image::load_from_memory_with_format(raw_bytes, guessed)
        .map_err(|e| format!("Failed decoding image: {e}"))?;
    let (width, height) = decoded.dimensions();

    let has_alpha = decoded.color().has_alpha();
    let (clean_bytes, ext, mime_type) = encode_clean_image(&decoded, has_alpha)?;

    if clean_bytes.len() > MAX_IMAGE_BYTES {
        return Err("Re-encoded image exceeded 5 MiB limit".to_string());
    }

    let sha256 = hex::encode(Sha256::digest(&clean_bytes));

    let originals_dir = media_root.join("originals");
    let previews_dir = media_root.join("previews");
    fs::create_dir_all(&originals_dir).map_err(|e| format!("mkdir originals failed: {e}"))?;
    fs::create_dir_all(&previews_dir).map_err(|e| format!("mkdir previews failed: {e}"))?;

    let orig_rel = format!("originals/{sha256}.{ext}");
    let orig_abs = media_root.join(&orig_rel);
    write_file_atomic_exclusive(&orig_abs, &clean_bytes)?;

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
        let abs = media_root.join(&rel);
        write_file_atomic_exclusive(&abs, &preview_bytes)?;
        rel
    } else {
        orig_rel.clone()
    };

    Ok(CachedMedia {
        sha256,
        original_url: original_url.to_string(),
        mime_type: mime_type.to_string(),
        byte_size: clean_bytes.len() as i64,
        width,
        height,
        original_rel_path: orig_rel,
        preview_rel_path: preview_rel,
    })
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
    tokio::task::spawn_blocking(move || {
        sanitize_and_store_image(&media_root, &raw_bytes, &image_url)
    })
    .await
    .map_err(|e| format!("Media worker join error: {e}"))?
}

pub async fn download_and_cache_image(
    media_root: PathBuf,
    image_url: String,
) -> Result<CachedMedia, String> {
    download_and_cache_image_inner(media_root, image_url, false).await
}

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
            let candidate = media_root.join(dir).join(format!("{sha256}.{ext}"));
            if candidate.exists() {
                let meta = fs::metadata(&candidate).map_err(|e| format!("Stat media failed: {e}"))?;
                if meta.len() as usize > MAX_IMAGE_BYTES {
                    return Err("Media file exceeds 5 MiB limit".to_string());
                }
                let bytes = fs::read(&candidate).map_err(|e| format!("Read media failed: {e}"))?;
                return Ok((bytes, mime));
            }
        }
    }

    Err("Media asset not found".to_string())
}

/// Startup-only disk garbage collector called exclusively inside `Database::open()` BEFORE
/// any media worker threads start. Removes unreferenced SHA-256 cached files under
/// `media/originals/` and `media/previews/`.
pub fn gc_unreferenced_media_files(media_root: &Path, live_hashes: &HashSet<String>) -> usize {
    let mut removed = 0usize;
    for dir_name in ["originals", "previews"] {
        let dir_path = media_root.join(dir_name);
        let Ok(entries) = fs::read_dir(&dir_path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_valid_sha256_hex(stem) {
                continue;
            }
            if !live_hashes.contains(stem) && fs::remove_file(&path).is_ok() {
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
}
