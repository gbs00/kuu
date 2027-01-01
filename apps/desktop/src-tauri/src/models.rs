use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipImageCandidate {
    pub original_url: String,
    pub alt: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipPayload {
    #[serde(default)]
    pub url: String,
    pub title: String,
    pub author: Option<String>,
    pub site_name: Option<String>,
    pub published_at: Option<String>,
    pub excerpt: Option<String>,
    pub content_markdown: String,
    pub content_html: Option<String>,
    pub tags: Option<Vec<String>>,
    pub status: Option<String>,
    pub source_type: Option<String>,
    pub images: Option<Vec<ClipImageCandidate>>,
    pub force_overwrite: Option<bool>,
}

pub const EVENT_ARTICLE_CLIPPED: &str = "kuu://article-clipped";
pub const EVENT_ARTICLE_MEDIA_READY: &str = "kuu://article-media-ready";
pub const EVENT_ARTICLE_CONTENT_UPDATED: &str = "kuu://article-content-updated";
pub const EVENT_FEED_REFRESHED: &str = "kuu://feed-refreshed";
pub const EVENT_WINDOW_HIDDEN: &str = "kuu://window-hidden";
pub const EVENT_WINDOW_SHOWN: &str = "kuu://window-shown";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArticleEventPayload {
    #[serde(with = "generation")]
    pub trash_generation: i64,
    pub article_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ArticleContentUpdatedPayload {
    #[serde(with = "generation")]
    pub trash_generation: i64,
    pub article_id: String,
    pub content_revision: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FeedRefreshedPayload {
    pub feed_id: String,
    pub added_count: usize,
    pub linked_count: usize,
    pub skipped_count: usize,
    pub not_modified: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaAssetRef {
    pub sha256: String,
    pub original_url: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub preview_url: String,
    pub original_local_url: String,
    pub picgo_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArticleSummary {
    #[serde(with = "generation")]
    pub trash_generation: i64,
    pub clip_frozen_at: Option<i64>,
    pub media_pinned_at: Option<i64>,
    pub display_title: String,
    pub display_excerpt: String,
    pub content_revision: i64,
    #[serde(skip)]
    pub(crate) rowid: i64,
    pub id: String,
    pub canonical_url: String,
    pub original_url: String,
    pub title: String,
    pub author: Option<String>,
    pub site_name: Option<String>,
    pub published_at: Option<String>,
    pub clipped_at: i64,
    pub updated_at: i64,
    pub status: String,
    pub source_type: String,
    pub excerpt: String,
    pub word_count: i64,
    pub reading_time_min: i64,
    pub tags: Vec<String>,
    pub lead_image_hash: Option<String>,
    pub is_starred: bool,
    pub scroll_progress: f64,
    pub highlight_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArticleDetail {
    #[serde(flatten)]
    pub summary: ArticleSummary,
    pub content_markdown: String,
    pub content_html: String,
    pub media_map: HashMap<String, MediaAssetRef>,
    pub obsidian_article_path: Option<String>,
    pub obsidian_notes_path: Option<String>,
    pub obsidian_synced_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArticleMediaResponse {
    #[serde(with = "generation")]
    pub trash_generation: i64,
    pub article_id: String,
    pub content_revision: i64,
    pub lead_image_hash: Option<String>,
    pub media_map: HashMap<String, MediaAssetRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipResponse {
    pub article: ArticleDetail,
    pub deduplicated: bool,
    pub preserved_user_edits: bool,
    #[serde(skip)]
    pub queue_urls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArticleCursor {
    pub clipped_at: i64,
    pub id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArticleListQuery {
    pub status: Option<String>,
    pub search: Option<String>,
    pub tag: Option<String>,
    #[serde(default)]
    pub feed_id: Option<String>,
    #[serde(default)]
    pub source_type: Option<String>,
    #[serde(default)]
    pub only_subscribed_feeds: Option<bool>,
    #[serde(default)]
    pub exclude_stress: Option<bool>,
    pub cursor: Option<ArticleCursor>,
    pub offset: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArticleListPage {
    pub items: Vec<ArticleSummary>,
    pub next_cursor: Option<ArticleCursor>,
    pub next_offset: Option<i64>,
    pub total_count: i64,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateArticlePatch {
    pub title: Option<String>,
    pub status: Option<String>,
    pub is_starred: Option<bool>,
    pub tags: Option<Vec<String>>,
    pub scroll_progress: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightItem {
    #[serde(with = "generation")]
    pub trash_generation: i64,
    pub article_display_title: String,
    #[serde(skip)]
    pub(crate) article_rowid: i64,
    pub id: String,
    pub article_id: String,
    pub article_title: Option<String>,
    pub article_url: Option<String>,
    pub color: String,
    pub quote: String,
    pub prefix: String,
    pub suffix: String,
    pub paragraph_index: i64,
    pub end_paragraph_index: i64,
    pub start_offset: i64,
    pub end_offset: i64,
    pub note: String,
    pub tags: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateHighlightInput {
    pub article_id: String,
    pub color: String,
    pub quote: String,
    pub prefix: String,
    pub suffix: String,
    pub paragraph_index: i64,
    pub end_paragraph_index: Option<i64>,
    pub start_offset: i64,
    pub end_offset: i64,
    pub note: Option<String>,
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub expected_content_revision: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateHighlightInput {
    pub id: String,
    pub color: Option<String>,
    pub note: Option<String>,
    pub tags: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightListQuery {
    pub article_id: Option<String>,
    pub color: Option<String>,
    pub search: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightListPage {
    pub items: Vec<HighlightItem>,
    pub total_count: i64,
    pub has_more: bool,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReaderSettings {
    pub theme: String,
    pub paper_grain: bool,
    pub font_family: String,
    pub font_size: u32,
    pub line_height: f64,
    pub content_width: u32,
    pub show_margin_notes: bool,
    pub obsidian_vault_path: String,
    pub obsidian_clippings_dir: String,
    pub obsidian_highlights_dir: String,
    pub image_strategy: String,
    pub picgo_server_url: String,
    pub picgo_uploader: String,
    pub picgo_config_name: String,
}

impl Default for ReaderSettings {
    fn default() -> Self {
        Self {
            theme: "warm".to_string(),
            paper_grain: true,
            font_family: "serif".to_string(),
            font_size: 17,
            line_height: 1.82,
            content_width: 680,
            show_margin_notes: true,
            obsidian_vault_path: String::new(),
            obsidian_clippings_dir: "00-收集箱Inbox/Clippings".to_string(),
            obsidian_highlights_dir: "10-阅读笔记/Highlights".to_string(),
            image_strategy: "picgo".to_string(),
            picgo_server_url: "http://127.0.0.1:36677/upload".to_string(),
            picgo_uploader: String::new(),
            picgo_config_name: String::new(),
        }
    }
}

/// Public ingest status returned to WebView UI — NEVER includes raw plaintext token.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestServerStatus {
    pub running: bool,
    pub bind_addr: String,
    pub token_preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PicGoHealthStatus {
    pub reachable: bool,
    pub endpoint: String,
    pub detail: String,
}

#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StressSeedResult {
    pub long_article_id: String,
    pub articles_created: usize,
    pub highlights_created: usize,
    pub images_created: usize,
    pub elapsed_ms: f64,
}

#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FtsBenchResult {
    pub query_count: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub total_hits: i64,
}

#[cfg(any(test, debug_assertions))]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteBurstResult {
    pub inserted_count: usize,
    pub elapsed_ms: f64,
    pub p95_write_ms: f64,
    pub max_write_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedItem {
    pub id: String,
    pub url: String,
    pub site_url: Option<String>,
    pub title: String,
    pub description: String,
    pub folder: String,
    pub fetch_interval_min: i64,
    pub fetch_full_text: bool,
    pub enabled: bool,
    pub last_fetched_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub last_error: Option<String>,
    pub consecutive_errors: i64,
    pub article_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddFeedInput {
    pub url: String,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub fetch_interval_min: Option<i64>,
    #[serde(default)]
    pub fetch_full_text: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedRefreshResult {
    pub feed_id: String,
    pub feed_title: String,
    pub added_count: usize,
    pub linked_count: usize,
    pub skipped_count: usize,
    pub not_modified: bool,
    pub media_queued_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddFeedResponse {
    pub feed: FeedItem,
    pub already_subscribed: bool,
    pub initial_refresh: Option<FeedRefreshResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateFeedPatch {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub fetch_interval_min: Option<i64>,
    #[serde(default)]
    pub fetch_full_text: Option<bool>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpmlImportResult {
    pub imported_count: usize,
    pub skipped_duplicate_count: usize,
    pub invalid_count: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FullTextFetchResult {
    pub article: ArticleDetail,
    pub upgraded: bool,
    pub reason: Option<String>,
    pub media_queued_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RssStats {
    pub total_subscribed_articles: i64,
    pub total_rss_articles: i64,
}

pub fn validate_article_status(status: &str) -> Result<&'static str, String> {
    match status {
        "inbox" => Ok("inbox"),
        "library" => Ok("library"),
        "archive" => Ok("archive"),

        other => Err(format!("Invalid article status: {other}")),
    }
}

pub fn validate_highlight_color(color: &str) -> Result<&'static str, String> {
    match color {
        "amber" => Ok("amber"),
        "sage" => Ok("sage"),
        "sky" => Ok("sky"),
        "rose" => Ok("rose"),
        "lavender" => Ok("lavender"),
        other => Err(format!("Invalid highlight color: {other}")),
    }
}

pub fn validate_source_type(source_type: &str) -> Result<&'static str, String> {
    match source_type {
        "clip" => Ok("clip"),
        "rss" => Ok("rss"),
        "manual" => Ok("manual"),
        other => Err(format!("Invalid source type: {other}")),
    }
}

pub mod generation {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn parse(s: &str) -> Result<i64, String> {
        s.parse::<i64>()
            .ok()
            .filter(|g| *g >= 0 && g.to_string() == s)
            .ok_or_else(|| "InvalidGeneration".into())
    }
    pub fn serialize<S: Serializer>(v: &i64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
        parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}
impl ArticleSummary {
    pub fn metadata_event(&self) -> serde_json::Value {
        serde_json::json!({"articleId":self.id,"trashGeneration":self.trash_generation.to_string(),"contentRevision":self.content_revision,"clipFrozenAt":self.clip_frozen_at,"mediaPinnedAt":self.media_pinned_at})
    }
}
pub const EVENT_ARTICLE_METADATA_UPDATED: &str = "kuu://article-metadata-updated";
