use crate::rss::{
    resolve_safe_http_url, ConvertedMarkdown, ImageSlot, ImageSlots, MAX_DOM_NODES,
    MAX_EXTRACTED_IMAGES, MAX_FULLTEXT_HTML_BYTES, MAX_MARKDOWN_BYTES,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use url::Url;

pub const DEFAULT_MANUAL_QUEUE_CAP: usize = 16;
pub const DEFAULT_AUTO_QUEUE_CAP: usize = 32;
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_RUST_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_WORKER_IDLE_MS: u64 = 40_000;
pub const DEFAULT_NODE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_NODE_FAILURE_CACHE_TTL: Duration = Duration::from_secs(60);
pub const DEFAULT_CIRCUIT_BREAKER_THRESHOLD: u32 = 3;
pub const DEFAULT_CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(60);
pub const MAX_WORKER_REQUEST_LINE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_WORKER_RESPONSE_LINE_BYTES: usize = 3 * 1024 * 1024;
pub const NODE_MAX_OLD_SPACE_MB: u32 = 192;
pub const MIN_NODE_MAJOR_VERSION: u32 = 18;
const MAX_NVM_SCAN_DIRS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractPriority {
    Manual,
    Auto,
}

#[derive(Debug, Clone)]
pub struct DefuddleWorkerConfig {
    pub node_override: Option<PathBuf>,
    pub script_override: Option<PathBuf>,
    pub extra_args: Vec<String>,
    pub request_timeout: Duration,
    pub rust_idle_timeout: Duration,
    pub worker_idle_ms: u64,
    pub max_response_line_bytes: usize,
    pub circuit_breaker_threshold: u32,
    pub circuit_breaker_cooldown: Duration,
    pub manual_queue_cap: usize,
    pub auto_queue_cap: usize,
    /// When true, skip Node `--version` check (used only by Fake Worker tests).
    pub skip_node_version_check: bool,
}

impl Default for DefuddleWorkerConfig {
    fn default() -> Self {
        Self {
            node_override: None,
            script_override: None,
            extra_args: Vec::new(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            rust_idle_timeout: DEFAULT_RUST_IDLE_TIMEOUT,
            worker_idle_ms: DEFAULT_WORKER_IDLE_MS,
            max_response_line_bytes: MAX_WORKER_RESPONSE_LINE_BYTES,
            circuit_breaker_threshold: DEFAULT_CIRCUIT_BREAKER_THRESHOLD,
            circuit_breaker_cooldown: DEFAULT_CIRCUIT_BREAKER_COOLDOWN,
            manual_queue_cap: DEFAULT_MANUAL_QUEUE_CAP,
            auto_queue_cap: DEFAULT_AUTO_QUEUE_CAP,
            skip_node_version_check: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum FullTextBackend {
    DefuddleWithFallback(DefuddleWorkerClient),
    RustOnly,
}

impl FullTextBackend {
    pub fn defuddle_with_fallback(app_handle: Option<AppHandle>) -> Self {
        Self::DefuddleWithFallback(DefuddleWorkerClient::new(
            app_handle,
            DefuddleWorkerConfig::default(),
        ))
    }

    pub fn rust_only() -> Self {
        Self::RustOnly
    }

    pub fn request_shutdown(&self) {
        if let Self::DefuddleWithFallback(client) = self {
            client.request_shutdown();
        }
    }

    pub async fn shutdown(&self) {
        if let Self::DefuddleWithFallback(client) = self {
            client.shutdown().await;
        }
    }

    pub fn shutdown_blocking(&self) {
        if let Self::DefuddleWithFallback(client) = self {
            client.shutdown_blocking();
        }
    }
}

#[derive(Debug, Serialize)]
struct WorkerRequestPayload<'a> {
    id: u64,
    url: &'a str,
    html: &'a str,
    #[serde(rename = "slotPrefix")]
    slot_prefix: &'a str,
}

#[derive(Debug, Deserialize)]
struct WorkerResponsePayload {
    id: i64,
    ok: bool,
    #[serde(default)]
    markdown: String,
    #[serde(default, rename = "imageUrls")]
    image_urls: Vec<String>,
    #[serde(default)]
    slots: Vec<ImageSlot>,
    #[serde(default)]
    error: Option<String>,
}

struct ExtractJob {
    html: String,
    url: String,
    deadline: Instant,
    reply: oneshot::Sender<Result<ConvertedMarkdown, String>>,
}

struct ActiveWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_task: tokio::task::JoinHandle<()>,
}

struct NodeProbeCache {
    node_path: Option<PathBuf>,
    probed_at: Instant,
}

#[derive(Debug, Clone)]
pub struct DefuddleWorkerClient {
    manual_tx: mpsc::Sender<ExtractJob>,
    auto_tx: mpsc::Sender<ExtractJob>,
    shutdown_tx: watch::Sender<bool>,
    request_timeout: Duration,
}

impl DefuddleWorkerClient {
    pub fn new(app_handle: Option<AppHandle>, config: DefuddleWorkerConfig) -> Self {
        let (manual_tx, manual_rx) = mpsc::channel(config.manual_queue_cap.max(1));
        let (auto_tx, auto_rx) = mpsc::channel(config.auto_queue_cap.max(1));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let request_timeout = config.request_timeout;

        tokio::spawn(run_worker_actor(
            app_handle,
            config,
            manual_rx,
            auto_rx,
            shutdown_rx,
        ));

        Self {
            manual_tx,
            auto_tx,
            shutdown_tx,
            request_timeout,
        }
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        // Wait with bounded deadline for the actor to kill & reap any busy child and exit cleanly
        let _ = tokio::time::timeout(Duration::from_secs(2), self.manual_tx.closed()).await;
    }

    pub fn shutdown_blocking(&self) {
        let _ = self.shutdown_tx.send(true);
        let tx = self.manual_tx.clone();
        // Run bounded wait on Tauri's runtime (works from sync RunEvent::Exit / menu handlers)
        tauri::async_runtime::block_on(async move {
            let _ = tokio::time::timeout(Duration::from_millis(1500), tx.closed()).await;
        });
    }

    pub async fn extract(
        &self,
        html: String,
        url: String,
        priority: ExtractPriority,
    ) -> Result<ConvertedMarkdown, String> {
        if html.len() > MAX_FULLTEXT_HTML_BYTES {
            return Err(format!(
                "HTML exceeds {} byte budget",
                MAX_FULLTEXT_HTML_BYTES
            ));
        }

        let deadline = Instant::now() + self.request_timeout;
        let (reply_tx, reply_rx) = oneshot::channel();
        let job = ExtractJob {
            html,
            url,
            deadline,
            reply: reply_tx,
        };

        let tx = match priority {
            ExtractPriority::Manual => &self.manual_tx,
            ExtractPriority::Auto => &self.auto_tx,
        };

        match tx.try_send(job) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err("defuddle_worker_queue_full".to_string());
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err("defuddle_worker_stopped".to_string());
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, reply_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("defuddle_worker_channel_closed".to_string()),
            Err(_) => Err("defuddle_worker_timeout".to_string()),
        }
    }
}

async fn run_worker_actor(
    app_handle: Option<AppHandle>,
    config: DefuddleWorkerConfig,
    mut manual_rx: mpsc::Receiver<ExtractJob>,
    mut auto_rx: mpsc::Receiver<ExtractJob>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut active: Option<ActiveWorker> = None;
    let mut node_cache: Option<NodeProbeCache> = None;
    let mut next_req_id: u64 = 1;
    let mut consecutive_failures: u32 = 0;
    let mut circuit_open_until: Option<Instant> = None;
    let mut idle_deadline: Option<Instant> = None;

    loop {
        if *shutdown_rx.borrow() {
            shutdown_active_worker(&mut active).await;
            break;
        }

        let idle_sleep = async {
            if let Some(deadline) = idle_deadline {
                tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            biased;

            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    shutdown_active_worker(&mut active).await;
                    break;
                }
            }

            maybe_job = manual_rx.recv() => {
                match maybe_job {
                    Some(job) => {
                        let should_exit = handle_job(
                            job,
                            &app_handle,
                            &config,
                            &mut active,
                            &mut node_cache,
                            &mut next_req_id,
                            &mut consecutive_failures,
                            &mut circuit_open_until,
                            &mut idle_deadline,
                            &mut shutdown_rx,
                        ).await;
                        if should_exit {
                            shutdown_active_worker(&mut active).await;
                            break;
                        }
                    }
                    None => {
                        shutdown_active_worker(&mut active).await;
                        break;
                    }
                }
            }

            maybe_job = auto_rx.recv() => {
                match maybe_job {
                    Some(job) => {
                        let should_exit = handle_job(
                            job,
                            &app_handle,
                            &config,
                            &mut active,
                            &mut node_cache,
                            &mut next_req_id,
                            &mut consecutive_failures,
                            &mut circuit_open_until,
                            &mut idle_deadline,
                            &mut shutdown_rx,
                        ).await;
                        if should_exit {
                            shutdown_active_worker(&mut active).await;
                            break;
                        }
                    }
                    None => {
                        shutdown_active_worker(&mut active).await;
                        break;
                    }
                }
            }

            _ = idle_sleep, if active.is_some() && idle_deadline.is_some() => {
                shutdown_active_worker(&mut active).await;
                idle_deadline = None;
            }
        }
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    loop {
        if shutdown_rx.changed().await.is_err() || *shutdown_rx.borrow() {
            return;
        }
    }
}

/// Returns `true` if shutdown was signaled while handling the job (actor should terminate immediately).
#[allow(clippy::too_many_arguments)]
async fn handle_job(
    job: ExtractJob,
    app_handle: &Option<AppHandle>,
    config: &DefuddleWorkerConfig,
    active: &mut Option<ActiveWorker>,
    node_cache: &mut Option<NodeProbeCache>,
    next_req_id: &mut u64,
    consecutive_failures: &mut u32,
    circuit_open_until: &mut Option<Instant>,
    idle_deadline: &mut Option<Instant>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if *shutdown_rx.borrow() {
        let _ = job.reply.send(Err("defuddle_worker_shutdown".to_string()));
        return true;
    }

    if job.reply.is_closed() {
        return false;
    }

    let now = Instant::now();
    if now >= job.deadline {
        let _ = job.reply.send(Err("defuddle_worker_deadline_exceeded".to_string()));
        return false;
    }

    if let Some(until) = *circuit_open_until {
        if now < until {
            let _ = job.reply.send(Err("defuddle_worker_circuit_open".to_string()));
            return false;
        }
        *circuit_open_until = None;
        *consecutive_failures = 0;
    }

    // Reap worker if it already exited unexpectedly (e.g., worker-side 40s idle exit or crash)
    if let Some(worker) = active.as_mut() {
        if let Ok(Some(_)) = worker.child.try_wait() {
            shutdown_active_worker(active).await;
            *idle_deadline = None;
        }
    }

    let remaining = job.deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        let _ = job.reply.send(Err("defuddle_worker_deadline_exceeded".to_string()));
        return false;
    }

    if active.is_none() {
        let spawn_result = tokio::select! {
            biased;
            _ = wait_for_shutdown(shutdown_rx) => {
                let _ = job.reply.send(Err("defuddle_worker_shutdown".to_string()));
                return true;
            }
            res = tokio::time::timeout(
                remaining,
                spawn_worker(app_handle, config, node_cache),
            ) => res,
        };

        match spawn_result {
            Ok(Ok(worker)) => {
                *active = Some(worker);
            }
            Ok(Err(err)) => {
                record_worker_failure(config, consecutive_failures, circuit_open_until);
                let _ = job.reply.send(Err(err));
                return false;
            }
            Err(_) => {
                record_worker_failure(config, consecutive_failures, circuit_open_until);
                let _ = job.reply.send(Err("defuddle_worker_spawn_timeout".to_string()));
                return false;
            }
        }
    }

    let req_id = *next_req_id;
    *next_req_id = next_req_id.wrapping_add(1).max(1);

    let remaining_io = job.deadline.saturating_duration_since(Instant::now());
    if remaining_io.is_zero() {
        let _ = job.reply.send(Err("defuddle_worker_deadline_exceeded".to_string()));
        return false;
    }

    let worker = active.as_mut().expect("active worker initialized");
    // P1-2: Allow shutdown to interrupt an in-flight busy child immediately and kill/reap it.
    let io_result = tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown_rx) => {
            kill_and_reap_active_worker(active).await;
            *idle_deadline = None;
            let _ = job.reply.send(Err("defuddle_worker_shutdown".to_string()));
            return true;
        }
        res = tokio::time::timeout(
            remaining_io,
            exchange_worker_request(worker, req_id, &job.url, &job.html, config.max_response_line_bytes),
        ) => res,
    };

    match io_result {
        Ok(Ok(WorkerExchangeOutcome::Accepted(converted))) => {
            *consecutive_failures = 0;
            *circuit_open_until = None;
            *idle_deadline = Some(Instant::now() + config.rust_idle_timeout);
            let _ = job.reply.send(Ok(converted));
        }
        Ok(Ok(WorkerExchangeOutcome::Rejected(reason))) => {
            // Worker responded cleanly and rejected bad HTML / fallback: keep process alive.
            *consecutive_failures = 0;
            *circuit_open_until = None;
            *idle_deadline = Some(Instant::now() + config.rust_idle_timeout);
            let _ = job.reply.send(Err(format!("defuddle_rejected:{reason}")));
        }
        Ok(Err(err)) => {
            // Protocol/IO/size/ID error -> kill & reap worker immediately so next request starts clean.
            kill_and_reap_active_worker(active).await;
            *idle_deadline = None;
            record_worker_failure(config, consecutive_failures, circuit_open_until);
            let _ = job.reply.send(Err(err));
        }
        Err(_) => {
            // Hard timeout -> kill & reap hung worker immediately.
            kill_and_reap_active_worker(active).await;
            *idle_deadline = None;
            record_worker_failure(config, consecutive_failures, circuit_open_until);
            let _ = job.reply.send(Err("defuddle_worker_timeout".to_string()));
        }
    }
    false
}

fn record_worker_failure(
    config: &DefuddleWorkerConfig,
    consecutive_failures: &mut u32,
    circuit_open_until: &mut Option<Instant>,
) {
    *consecutive_failures = consecutive_failures.saturating_add(1);
    if *consecutive_failures >= config.circuit_breaker_threshold {
        *circuit_open_until = Some(Instant::now() + config.circuit_breaker_cooldown);
        eprintln!(
            "[kuu] Defuddle worker entered {:?} fallback cooldown after {} consecutive failures",
            config.circuit_breaker_cooldown, *consecutive_failures
        );
    }
}

enum WorkerExchangeOutcome {
    Accepted(ConvertedMarkdown),
    Rejected(String),
}

async fn exchange_worker_request(
    worker: &mut ActiveWorker,
    req_id: u64,
    url: &str,
    html: &str,
    max_response_line_bytes: usize,
) -> Result<WorkerExchangeOutcome, String> {
    let mut slots = ImageSlots::fresh();
    let payload = WorkerRequestPayload {
        slot_prefix: &slots.prefix,
        id: req_id,
        url,
        html,
    };
    let mut line = serde_json::to_vec(&payload)
        .map_err(|e| format!("Failed serializing worker request: {e}"))?;
    line.push(b'\n');

    // P2-8: Reject serialized JSON lines exceeding worker's line cap BEFORE writing so a
    // heavily-escaped 4 MiB HTML does not cause an ID=-1 protocol error or trip the circuit breaker.
    if line.len() > MAX_WORKER_REQUEST_LINE_BYTES {
        return Ok(WorkerExchangeOutcome::Rejected(
            "request_line_too_large".to_string(),
        ));
    }

    worker
        .stdin
        .write_all(&line)
        .await
        .map_err(|e| format!("Failed writing to Defuddle worker stdin: {e}"))?;
    worker
        .stdin
        .flush()
        .await
        .map_err(|e| format!("Failed flushing Defuddle worker stdin: {e}"))?;

    let raw_line = read_bounded_line(&mut worker.stdout, max_response_line_bytes).await?;
    let parsed: WorkerResponsePayload = serde_json::from_slice(&raw_line)
        .map_err(|e| format!("Invalid JSON from Defuddle worker: {e}"))?;

    if parsed.id != req_id as i64 {
        return Err(format!(
            "Defuddle worker response ID mismatch (expected {req_id}, got {})",
            parsed.id
        ));
    }

    if !parsed.ok {
        let reason = parsed
            .error
            .unwrap_or_else(|| "extraction_rejected".to_string());
        return Ok(WorkerExchangeOutcome::Rejected(reason));
    }

    // Re-validate and bound Markdown & image URLs on the Rust side (never blindly trust subprocess output)
    if parsed.markdown.len() > MAX_MARKDOWN_BYTES {
        return Ok(WorkerExchangeOutcome::Rejected(
            "markdown_too_large".to_string(),
        ));
    }
    let markdown = parsed.markdown.trim().to_string();
    if markdown.is_empty() {
        return Ok(WorkerExchangeOutcome::Rejected("empty_markdown".to_string()));
    }

    let base_url = Url::parse(url).ok();
    if parsed.slots.len() > MAX_DOM_NODES {
        return Ok(WorkerExchangeOutcome::Rejected(
            "too_many_image_slots".into(),
        ));
    }
    for (id, mut slot) in parsed.slots.into_iter().enumerate() {
        let Some(url) = resolve_safe_http_url(&slot.url, base_url.as_ref()) else {
            return Ok(WorkerExchangeOutcome::Rejected("invalid_slot_url".into()));
        };
        if slot.slot_id != id || slot.inline != crate::media::is_kuu_inline_url(url.as_str()) {
            return Ok(WorkerExchangeOutcome::Rejected(
                "invalid_slot_identity".into(),
            ));
        }
        slot.url = url.into();
        slots.entries.push(slot);
    }
    let mut seen = HashSet::new();
    let mut image_urls = Vec::new();
    for raw in parsed.image_urls {
        if image_urls.len() >= MAX_EXTRACTED_IMAGES {
            break;
        }
        if let Some(resolved) = resolve_safe_http_url(&raw, base_url.as_ref()) {
            let s = resolved.to_string();
            if (crate::media::is_remote_image_candidate(&s) || crate::media::is_kuu_inline_url(&s))
                && seen.insert(s.clone())
            {
                image_urls.push(s);
            }
        }
    }

    Ok(WorkerExchangeOutcome::Accepted(ConvertedMarkdown {
        markdown,
        slots,
        image_urls,
    }))
}

/// Reads a single `\n`-delimited line from an async buffered reader with a strict hard byte budget.
/// Prevents OOM if a misbehaving child process emits an unbounded line without newlines.
pub async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(4096.min(max_bytes));
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| format!("Failed reading Defuddle worker stdout: {e}"))?;
        if available.is_empty() {
            if out.is_empty() {
                return Err("Defuddle worker closed stdout unexpectedly".to_string());
            }
            return Ok(out);
        }

        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..nl_pos];
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!(
                    "Defuddle worker response line exceeded {} byte limit",
                    max_bytes
                ));
            }
            out.extend_from_slice(chunk);
            reader.consume(nl_pos + 1);
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(out);
        }

        if out.len().saturating_add(available.len()) > max_bytes {
            return Err(format!(
                "Defuddle worker response line exceeded {} byte limit",
                max_bytes
            ));
        }
        out.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
}

async fn shutdown_active_worker(active: &mut Option<ActiveWorker>) {
    let Some(mut worker) = active.take() else {
        return;
    };
    // Close stdin first to request graceful EOF exit
    drop(worker.stdin);
    let exited = tokio::time::timeout(Duration::from_millis(500), worker.child.wait()).await;
    if exited.is_err() {
        let _ = worker.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(1), worker.child.wait()).await;
    }
    worker.stderr_task.abort();
}

async fn kill_and_reap_active_worker(active: &mut Option<ActiveWorker>) {
    let Some(mut worker) = active.take() else {
        return;
    };
    drop(worker.stdin);
    let _ = worker.child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(1), worker.child.wait()).await;
    worker.stderr_task.abort();
}

async fn spawn_worker(
    app_handle: &Option<AppHandle>,
    config: &DefuddleWorkerConfig,
    node_cache: &mut Option<NodeProbeCache>,
) -> Result<ActiveWorker, String> {
    let script_path = resolve_worker_script(app_handle, config)?;
    let node_bin = resolve_and_cache_node_binary(config, node_cache).await?;

    let mut cmd = Command::new(&node_bin);
    cmd.env_clear()
        .env("NODE_NO_WARNINGS", "1")
        .env("TZ", "UTC")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if !config.skip_node_version_check {
        cmd.arg(format!("--max-old-space-size={NODE_MAX_OLD_SPACE_MB}"));
    }
    cmd.arg(&script_path);
    cmd.arg(format!("--idle-ms={}", config.worker_idle_ms));
    for arg in &config.extra_args {
        cmd.arg(arg);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed spawning Defuddle worker: {e}"))?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Defuddle worker stdin unavailable".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Defuddle worker stdout unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Defuddle worker stderr unavailable".to_string())?;

    // Continuously drain stderr so pipe buffers never fill up and deadlock the child.
    let stderr_task = tokio::spawn(async move {
        let mut reader = stderr;
        let mut buf = [0u8; 4096];
        let mut logged_bytes = 0usize;
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if logged_bytes < 2048 {
                let text = String::from_utf8_lossy(&buf[..n]);
                let safe_preview: String = text
                    .chars()
                    .filter(|c| !c.is_control() || *c == ' ')
                    .take(240)
                    .collect();
                if !safe_preview.trim().is_empty() {
                    eprintln!("[kuu][defuddle-worker] {}", safe_preview.trim());
                    logged_bytes += safe_preview.len();
                }
            }
        }
    });

    Ok(ActiveWorker {
        child,
        stdin,
        stdout: BufReader::new(stdout),
        stderr_task,
    })
}

fn resolve_worker_script(
    app_handle: &Option<AppHandle>,
    config: &DefuddleWorkerConfig,
) -> Result<PathBuf, String> {
    if let Some(path) = &config.script_override {
        if path.is_file() {
            return Ok(path.clone());
        }
        return Err("Configured Defuddle worker script does not exist".to_string());
    }

    // In release builds, strictly refuse arbitrary env script overrides (P0-3).
    #[cfg(any(debug_assertions, test))]
    if let Ok(env_path) = std::env::var("KUU_DEFUDDLE_WORKER") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Ok(p);
            }
        }
    }

    if let Some(handle) = app_handle {
        if let Ok(res_dir) = handle.path().resource_dir() {
            let direct = res_dir.join("defuddle-worker.cjs");
            if direct.is_file() {
                return Ok(direct);
            }
            let nested = res_dir.join("resources").join("defuddle-worker.cjs");
            if nested.is_file() {
                return Ok(nested);
            }
        }
    }

    #[cfg(any(debug_assertions, test))]
    {
        let dev_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("defuddle-worker.cjs");
        if dev_path.is_file() {
            return Ok(dev_path);
        }
    }

    Err("Defuddle worker script not found".to_string())
}

async fn resolve_and_cache_node_binary(
    config: &DefuddleWorkerConfig,
    cache: &mut Option<NodeProbeCache>,
) -> Result<PathBuf, String> {
    if let Some(override_bin) = &config.node_override {
        if config.skip_node_version_check {
            if is_executable_file(override_bin) {
                return Ok(override_bin.clone());
            }
            return Err("Configured node override binary is not executable".to_string());
        }
        if verify_node_binary(override_bin).await {
            return Ok(override_bin.clone());
        }
        return Err("Configured node override binary failed version check".to_string());
    }

    if let Some(entry) = cache.as_ref() {
        match &entry.node_path {
            Some(p) if is_executable_file(p) => return Ok(p.clone()),
            None if entry.probed_at.elapsed() < DEFAULT_NODE_FAILURE_CACHE_TTL => {
                return Err("Node >= 18 runtime unavailable (cached)".to_string());
            }
            _ => {}
        }
    }

    let candidates = collect_node_candidates();
    for candidate in candidates {
        if verify_node_binary(&candidate).await {
            *cache = Some(NodeProbeCache {
                node_path: Some(candidate.clone()),
                probed_at: Instant::now(),
            });
            return Ok(candidate);
        }
    }

    *cache = Some(NodeProbeCache {
        node_path: None,
        probed_at: Instant::now(),
    });
    Err("No compatible Node.js (>= 18) runtime found on host".to_string())
}

fn collect_node_candidates() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push_unique = |p: PathBuf| {
        if seen.insert(p.clone()) {
            candidates.push(p);
        }
    };

    if let Ok(env_bin) = std::env::var("KUU_NODE_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            push_unique(PathBuf::from(trimmed));
        }
    }

    push_unique(PathBuf::from("/opt/homebrew/bin/node"));
    push_unique(PathBuf::from("/usr/local/bin/node"));

    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        push_unique(home.join(".volta/bin/node"));

        // Bounded static scan of nvm/fnm directories without invoking user shell profiles
        scan_versioned_node_dirs(&home.join(".nvm/versions/node"), "bin/node", &mut push_unique);
        scan_versioned_node_dirs(
            &home.join(".fnm/node-versions"),
            "installation/bin/node",
            &mut push_unique,
        );
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            push_unique(dir.join("node"));
        }
    }

    candidates
}

fn scan_versioned_node_dirs<F: FnMut(PathBuf)>(base: &Path, rel_bin: &str, push: &mut F) {
    let Ok(read_dir) = std::fs::read_dir(base) else {
        return;
    };
    let mut dirs: Vec<(u32, u32, u32, PathBuf)> = Vec::new();
    for entry in read_dir.flatten().take(MAX_NVM_SCAN_DIRS * 2) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let ver = parse_semver_tuple(&name.to_string_lossy()).unwrap_or((0, 0, 0));
        dirs.push((ver.0, ver.1, ver.2, path));
    }
    dirs.sort_by_key(|b| std::cmp::Reverse((b.0, b.1, b.2)));
    for (_, _, _, dir) in dirs.into_iter().take(MAX_NVM_SCAN_DIRS) {
        push(dir.join(rel_bin));
    }
}

fn parse_semver_tuple(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| s.split('-').next())
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor, patch))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

async fn verify_node_binary(path: &Path) -> bool {
    if !is_executable_file(path) {
        return false;
    }
    let output = tokio::time::timeout(
        DEFAULT_NODE_PROBE_TIMEOUT,
        Command::new(path)
            .arg("--version")
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;

    let Ok(Ok(out)) = output else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let ver_str = String::from_utf8_lossy(&out.stdout);
    matches!(
        parse_semver_tuple(&ver_str),
        Some((major, _, _)) if major >= MIN_NODE_MAJOR_VERSION
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn read_bounded_line_rejects_unbounded_stream_without_oom() {
        let huge = vec![b'a'; 2048];
        let mut reader = BufReader::new(Cursor::new(huge));
        let err = read_bounded_line(&mut reader, 1024).await.unwrap_err();
        assert!(err.contains("exceeded 1024 byte limit"), "got: {err}");

        let ok_data = b"{\"id\":1,\"ok\":true}\n";
        let mut ok_reader = BufReader::new(Cursor::new(ok_data.to_vec()));
        let line = read_bounded_line(&mut ok_reader, 1024).await.unwrap();
        assert_eq!(line, b"{\"id\":1,\"ok\":true}");
    }

    #[tokio::test]
    async fn fake_worker_handles_priority_timeout_bad_id_oversized_response_idle_exit_and_rewake() {
        let dir = tempfile::tempdir().unwrap();
        let pid_log = dir.path().join("pids.log");
        let fake_script = dir.path().join("fake-worker.sh");

        // Lightweight POSIX shell Fake Worker (zero Node dependency)
        let script_body = format!(
            r#"#!/bin/sh
echo $$ >> "{}"
while IFS= read -r line; do
  case "$line" in
    *"__SLEEP__"*)
      sleep 2
      printf '{{"id":1,"ok":true,"markdown":"late","imageUrls":[]}}\n'
      ;;
    *"__BAD_ID__"*)
      printf '{{"id":999999,"ok":true,"markdown":"wrong","imageUrls":[]}}\n'
      ;;
    *"__HUGE__"*)
      # Emit > 4 KiB line without exceeding shell speed
      printf '{{"id":1,"ok":true,"markdown":"'
      i=0
      while [ $i -lt 300 ]; do
        printf '0123456789abcdef0123456789abcdef'
        i=$((i + 1))
      done
      printf '","imageUrls":[]}}\n'
      ;;
    *"__REJECT__"*)
      req_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"id":%s,"ok":false,"markdown":"","imageUrls":[],"error":"defuddle_fallback_response"}}\n' "$req_id"
      ;;
    *)
      req_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
      printf '{{"id":%s,"ok":true,"markdown":"Clean extracted content from fake worker.","imageUrls":["https://example.com/a.png","javascript:alert(1)"]}}\n' "$req_id"
      ;;
  esac
done
"#,
            pid_log.display()
        );
        std::fs::write(&fake_script, script_body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_script, perms).unwrap();
        }

        let client = DefuddleWorkerClient::new(
            None,
            DefuddleWorkerConfig {
                node_override: Some(PathBuf::from("/bin/sh")),
                script_override: Some(fake_script),
                request_timeout: Duration::from_millis(350),
                rust_idle_timeout: Duration::from_millis(250),
                worker_idle_ms: 5000,
                max_response_line_bytes: 2048,
                circuit_breaker_threshold: 5,
                circuit_breaker_cooldown: Duration::from_secs(5),
                skip_node_version_check: true,
                ..Default::default()
            },
        );

        // 1. Normal extraction + Rust-side URL filtering (drops javascript: URL)
        let ok = client
            .extract("<p>hello</p>".to_string(), "https://example.com/1".to_string(), ExtractPriority::Manual)
            .await
            .unwrap();
        assert_eq!(ok.markdown, "Clean extracted content from fake worker.");
        assert_eq!(ok.image_urls, vec!["https://example.com/a.png".to_string()]);

        // 2. Clean rejection keeps worker alive (same PID)
        let rejected = client
            .extract("__REJECT__".to_string(), "https://example.com/2".to_string(), ExtractPriority::Auto)
            .await
            .unwrap_err();
        assert!(rejected.contains("defuddle_rejected:defuddle_fallback_response"));
        let pids_before_idle = std::fs::read_to_string(&pid_log).unwrap();
        assert_eq!(pids_before_idle.lines().count(), 1, "worker should be reused across healthy calls");

        // 3. Wait past 250ms idle timeout -> worker exits -> next call respawns a new PID
        tokio::time::sleep(Duration::from_millis(450)).await;
        let ok2 = client
            .extract("<p>rewake</p>".to_string(), "https://example.com/3".to_string(), ExtractPriority::Manual)
            .await
            .unwrap();
        assert_eq!(ok2.markdown, "Clean extracted content from fake worker.");
        let pids_after_rewake = std::fs::read_to_string(&pid_log).unwrap();
        assert_eq!(pids_after_rewake.lines().count(), 2, "worker should idle-exit and cleanly respawn");

        // 4. Timeout kills hung worker and recovers cleanly on next call
        let timeout_err = client
            .extract("__SLEEP__".to_string(), "https://example.com/4".to_string(), ExtractPriority::Auto)
            .await
            .unwrap_err();
        assert!(timeout_err.contains("timeout"), "got: {timeout_err}");

        // 5. Wrong response ID kills worker and rejects
        let bad_id_err = client
            .extract("__BAD_ID__".to_string(), "https://example.com/5".to_string(), ExtractPriority::Manual)
            .await
            .unwrap_err();
        assert!(bad_id_err.contains("mismatch"), "got: {bad_id_err}");

        // 6. Oversized response line triggers bounded reader rejection & kills worker
        let huge_err = client
            .extract("__HUGE__".to_string(), "https://example.com/6".to_string(), ExtractPriority::Manual)
            .await
            .unwrap_err();
        assert!(huge_err.contains("exceeded"), "got: {huge_err}");

        // 7. Recovers cleanly after faults
        let ok3 = client
            .extract("<p>recovered</p>".to_string(), "https://example.com/7".to_string(), ExtractPriority::Manual)
            .await
            .unwrap();
        assert_eq!(ok3.markdown, "Clean extracted content from fake worker.");

        client.shutdown().await;
    }

    #[tokio::test]
    async fn circuit_breaker_opens_after_consecutive_failures_and_manual_preempts_auto() {
        let dir = tempfile::tempdir().unwrap();
        let bad_script = dir.path().join("missing-worker.cjs");

        let broken_client = DefuddleWorkerClient::new(
            None,
            DefuddleWorkerConfig {
                node_override: Some(PathBuf::from("/bin/sh")),
                script_override: Some(bad_script),
                request_timeout: Duration::from_millis(300),
                circuit_breaker_threshold: 2,
                circuit_breaker_cooldown: Duration::from_secs(30),
                skip_node_version_check: true,
                ..Default::default()
            },
        );

        let e1 = broken_client
            .extract("<p>1</p>".into(), "https://example.com/1".into(), ExtractPriority::Auto)
            .await
            .unwrap_err();
        assert!(e1.contains("does not exist"), "got: {e1}");
        let e2 = broken_client
            .extract("<p>2</p>".into(), "https://example.com/2".into(), ExtractPriority::Auto)
            .await
            .unwrap_err();
        assert!(e2.contains("does not exist"), "got: {e2}");
        let e3 = broken_client
            .extract("<p>3</p>".into(), "https://example.com/3".into(), ExtractPriority::Auto)
            .await
            .unwrap_err();
        assert!(e3.contains("circuit_open"), "expected circuit_open, got: {e3}");
        broken_client.shutdown().await;

        // Manual priority preempts queued Auto requests
        let order_log = dir.path().join("order.log");
        let slow_script = dir.path().join("order-worker.sh");
        let script_body = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  req_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  tag=$(printf '%s' "$line" | sed -n 's/.*"html":"\([^"]*\)".*/\1/p')
  echo "$tag" >> "{}"
  if [ "$tag" = "first_auto" ]; then
    sleep 0.15
  fi
  printf '{{"id":%s,"ok":true,"markdown":"ok:%s","imageUrls":[]}}\n' "$req_id" "$tag"
done
"#,
            order_log.display()
        );
        std::fs::write(&slow_script, script_body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&slow_script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&slow_script, perms).unwrap();
        }

        let prio_client = DefuddleWorkerClient::new(
            None,
            DefuddleWorkerConfig {
                node_override: Some(PathBuf::from("/bin/sh")),
                script_override: Some(slow_script),
                request_timeout: Duration::from_secs(3),
                rust_idle_timeout: Duration::from_secs(5),
                skip_node_version_check: true,
                ..Default::default()
            },
        );

        let c1 = prio_client.clone();
        let f1 = tokio::spawn(async move {
            c1.extract("first_auto".into(), "https://example.com/1".into(), ExtractPriority::Auto).await
        });
        // Give f1 a moment to start processing on the worker
        tokio::time::sleep(Duration::from_millis(30)).await;

        let c2 = prio_client.clone();
        let f2 = tokio::spawn(async move {
            c2.extract("queued_auto".into(), "https://example.com/2".into(), ExtractPriority::Auto).await
        });
        let c3 = prio_client.clone();
        let f3 = tokio::spawn(async move {
            c3.extract("urgent_manual".into(), "https://example.com/3".into(), ExtractPriority::Manual).await
        });

        let (r1, r2, r3) = tokio::join!(f1, f2, f3);
        assert_eq!(r1.unwrap().unwrap().markdown, "ok:first_auto");
        assert_eq!(r2.unwrap().unwrap().markdown, "ok:queued_auto");
        assert_eq!(r3.unwrap().unwrap().markdown, "ok:urgent_manual");

        let lines: Vec<String> = std::fs::read_to_string(&order_log)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines, vec!["first_auto", "urgent_manual", "queued_auto"]);
        prio_client.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_interrupts_and_reaps_busy_worker_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("busy.pid");
        let busy_script = dir.path().join("busy-worker.sh");

        std::fs::write(
            &busy_script,
            format!(
                r#"#!/bin/sh
echo $$ > "{}"
while IFS= read -r line; do
  sleep 10
done
"#,
                pid_file.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&busy_script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&busy_script, perms).unwrap();
        }

        let client = DefuddleWorkerClient::new(
            None,
            DefuddleWorkerConfig {
                node_override: Some(PathBuf::from("/bin/sh")),
                script_override: Some(busy_script),
                request_timeout: Duration::from_secs(10),
                rust_idle_timeout: Duration::from_secs(10),
                skip_node_version_check: true,
                ..Default::default()
            },
        );

        let c_req = client.clone();
        let req_handle = tokio::spawn(async move {
            c_req
                .extract("<p>busy</p>".into(), "https://example.com/busy".into(), ExtractPriority::Manual)
                .await
        });

        // Wait briefly until the busy worker actually wrote a valid positive integer PID
        let mut recorded_pid: Option<u32> = None;
        for _ in 0..40 {
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    if pid > 0 {
                        recorded_pid = Some(pid);
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let busy_pid = recorded_pid.expect("busy worker must write a valid positive PID");

        let start = Instant::now();
        client.shutdown().await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown should interrupt and reap busy worker quickly, took {:?}",
            elapsed
        );

        let err = req_handle.await.unwrap().unwrap_err();
        assert!(
            err.contains("shutdown") || err.contains("closed"),
            "expected shutdown error, got: {err}"
        );

        #[cfg(unix)]
        {
            let status = std::process::Command::new("/bin/kill")
                .args(["-0", &busy_pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("/bin/kill -0 must execute cleanly");
            assert!(
                !status.success(),
                "busy worker PID {busy_pid} must be killed and reaped on shutdown"
            );
        }
    }

    #[tokio::test]
    #[ignore = "real Node CJS integration test with RSS queue"]
    async fn real_bundled_defuddle_worker_only_surviving_slots_reach_queue() {
        use crate::media::{ImageJob, MediaCacheQueue, MediaJobKind};
        use crate::rss::{finalize_fulltext, preprocess_fulltext_html_inline_data_uris};
        let raw = format!(
            r#"<html><body><article class="post-content"><h1>真实图示</h1>
            <p>{}</p><p>![demo](https://cdn.site/x.png)</p>
            <table><tr>{}<td><img src="https://cdn.site/x.png"></td></tr></table>
            <p>![](&lt;https://broken.example/a<img src="https://cdn.site/real.png" alt="kept"></p>
            <p><a href="/detail">查看图示 <img data-echo="https://cdn.site/lazy.png"
            src="data:image/png;base64,AAAA"></a></p></article></body></html>"#,
            "这是一篇介绍图片与代码用法的技术长文，每一个示例都要和真实的插图区分开。".repeat(12),
            "<td>示例</td>".repeat(64)
        );
        let prep = preprocess_fulltext_html_inline_data_uris(&raw).unwrap();
        let client = DefuddleWorkerClient::new(
            None,
            DefuddleWorkerConfig {
                script_override: Some(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/defuddle-worker.cjs"),
                ),
                ..Default::default()
            },
        );
        let converted = client
            .extract(
                prep.html,
                "https://blog.site/post".into(),
                ExtractPriority::Manual,
            )
            .await
            .unwrap();
        client.shutdown().await;
        let prefix = converted.slots.prefix.clone();
        let article =
            finalize_fulltext(converted, prep.inline_prefix.clone(), prep.inline_payloads)
                .await
                .unwrap();
        assert!(
            !article.markdown.contains(&prefix) && !article.markdown.contains(&prep.inline_prefix)
        );
        assert!(
            article.markdown.contains("broken.example/a")
                && article
                    .markdown
                    .contains("![kept](<https://cdn.site/real.png>)"),
            "{}",
            article.markdown
        );
        let (queue, _clip, mut rss) = MediaCacheQueue::new_with_channels_for_test(1, 1);
        queue.enqueue_rss(ImageJob {
            expected_trash_generation: 0,
            article_id: "slots".into(),
            expected_content_revision: 2,
            urls: article.candidates.remote_urls,
            kind: MediaJobKind::AutoRss { feed_id: None },
        });
        assert_eq!(
            rss.try_recv().unwrap().job.urls,
            ["https://cdn.site/real.png", "https://cdn.site/lazy.png"]
        );
    }

    #[tokio::test]
    #[ignore = "real Node CJS integration test with large inline images"]
    async fn real_bundled_defuddle_worker_large_inline_raster_and_svg() {
        use crate::rss::{
            finalize_fulltext, preprocess_fulltext_html_inline_data_uris, simple_base64_encode,
        };
        use rand::{RngCore, SeedableRng};
        let mut bytes = vec![0_u8; 1024 * 1024 * 3];
        rand::rngs::StdRng::seed_from_u64(42).fill_bytes(&mut bytes);
        let png = image::RgbImage::from_raw(1024, 1024, bytes).unwrap();
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(png)
            .write_to(&mut buf, image::ImageFormat::Png)
            .unwrap();
        let raster = simple_base64_encode(buf.get_ref());
        let svg = simple_base64_encode(
            format!("<svg><!--{}--></svg>", "x".repeat(1024 * 1024)).as_bytes(),
        );
        let raw = format!(
            r#"<!doctype html><html><head><title>内联图实测</title></head><body>
          <article class="post-content"><h1>内联图实测</h1><p>{}</p>
          <p><img alt="按下 ` 键\" src="data:image/png;base64,{raster}"></p>
          <p><img alt="unsafe" src=data:image/svg+xml;base64,{svg} title="SVG"></p>
          <ul><li><pre><code>![示例](https://cdn.site/example.png)</code></pre></li></ul>
          <p>字面示例 ![fake](https://cdn.site/prose.png)</p>
          <p>![](&lt;https://broken.example/a<img src="https://cdn.site/real.png" alt="real"></p>
          <p>这是文章的结尾，确认提取器可以正常返回包含真实图片的正文。</p></article></body></html>"#,
            "真实打包提取器需要保留文章中的大尺寸光栅图片，同时避免将内联资源传入子进程。"
                .repeat(8)
        );
        assert!(
            raw.len() > 5 * 1024 * 1024 && raw.len() <= crate::media::MAX_FULLTEXT_RAW_HTML_BYTES
        );
        let prep = preprocess_fulltext_html_inline_data_uris(&raw).unwrap();
        assert_eq!(prep.inline_payloads.len(), 1);
        assert!(!prep.html.contains("base64,"));
        let client = DefuddleWorkerClient::new(
            None,
            DefuddleWorkerConfig {
                script_override: Some(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/defuddle-worker.cjs"),
                ),
                ..Default::default()
            },
        );
        // Call the worker directly. Rust fallback cannot make this test pass.
        let converted = client
            .extract(
                prep.html,
                "https://blog.site/inline".into(),
                ExtractPriority::Manual,
            )
            .await
            .expect("real bundled Defuddle worker");
        client.shutdown().await;
        assert!(
            converted.markdown.contains(&converted.slots.prefix),
            "{}",
            converted.markdown
        );
        assert!(converted.markdown.contains("真实打包提取器"));
        let result = finalize_fulltext(converted, prep.inline_prefix.clone(), prep.inline_payloads)
            .await
            .unwrap();
        assert!(!result.markdown.contains(&prep.inline_prefix));
        assert!(!result.markdown.contains("data:image/"));
        assert_eq!(result.candidates.remote_urls, ["https://cdn.site/real.png"]);
        assert_eq!(result.candidates.inline.len(), 1);
        let image = &result.candidates.inline[0].media;
        assert_eq!((image.width, image.height), (1024, 1024));
        assert!(result.markdown.contains(&image.original_url));
    }

    #[tokio::test]
    #[ignore = "real Node CJS integration test; run explicitly with --ignored"]
    async fn real_bundled_defuddle_worker_extracts_end_to_end_when_node_present() {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("defuddle-worker.cjs");
        assert!(
            script.is_file(),
            "Missing bundled Defuddle worker at {}. Run `npm -w @kuu/extractor run build` first.",
            script.display()
        );
        let content = std::fs::read_to_string(&script)
            .expect("Failed reading bundled defuddle-worker.cjs");
        assert!(
            !content.contains("KUU_DEFUDDLE_WORKER_UNBUILT_STUB"),
            "defuddle-worker.cjs is still an unbuilt stub; run `npm -w @kuu/extractor run build` first."
        );

        let mut cache = None;
        let cfg = DefuddleWorkerConfig::default();
        resolve_and_cache_node_binary(&cfg, &mut cache)
            .await
            .expect("Node.js >= 18 runtime is required to run real_bundled_defuddle_worker");

        let client = DefuddleWorkerClient::new(
            None,
            DefuddleWorkerConfig {
                script_override: Some(script),
                rust_idle_timeout: Duration::from_secs(2),
                worker_idle_ms: 4000,
                ..Default::default()
            },
        );

        let html = r#"<!doctype html>
<html>
  <head>
    <title>真实集成测试</title>
    <meta property="og:image" content="https://example.com/cover.png" />
  </head>
  <body>
    <header><nav><a href="/">Home</a><a href="/about">About</a></nav></header>
    <main>
      <article class="post-content">
        <h1>真实集成测试</h1>
        <p>这是一段用于端到端验证真实打包 defuddle-worker.cjs 的完整文章正文，包含足够的中文字符以确保通过内容质量闸门。</p>
        <p>第二段附带一张含括号与签名参数的配图，检验 Markdown 链接与缓存候选列表完全一致：<img src="/img/chart(1).png?sig=a%26b" alt="图表[1]" /></p>
      </article>
    </main>
    <footer>All rights reserved</footer>
  </body>
</html>"#;

        let res = client
            .extract(
                html.to_string(),
                "https://shaonan.blog/posts/integration".to_string(),
                ExtractPriority::Manual,
            )
            .await
            .expect("bundled Defuddle worker should extract cleanly");

        let slot_prefix = res.slots.prefix.clone();
        let res = crate::rss::finalize_fulltext(
            res,
            "https://kuu-inline.invalid/unused/".into(),
            Default::default(),
        )
        .await
        .unwrap();
        assert!(!res.markdown.contains(&slot_prefix));
        assert!(res.markdown.contains("这是一段用于端到端验证真实打包"));
        assert!(res
            .markdown
            .contains("![图表\\[1\\]](<https://shaonan.blog/img/chart(1).png?sig=a%26b>)"));
        assert_eq!(
            res.candidates.remote_urls,
            vec!["https://shaonan.blog/img/chart(1).png?sig=a%26b".to_string()]
        );
        assert!(!res.markdown.contains("https://example.com/cover.png"));

        client.shutdown().await;
    }
}
