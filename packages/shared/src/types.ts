export type ArticleStatus = "inbox" | "library" | "archive";

export type ArticleSourceType = "clip" | "rss" | "manual";

export type HighlightColor = "amber" | "sage" | "sky" | "rose" | "lavender";

export type ReaderTheme = "paper" | "warm" | "stone" | "ink";

export type ReaderFontFamily = "sans" | "serif" | "kai" | "mono-editorial";

export type ImageUploadStrategy = "picgo" | "obsidian_local" | "remote_link";

export interface ClipImageCandidate {
  originalUrl: string;
  alt?: string;
  width?: number;
  height?: number;
}

export interface ClipPayload {
  url: string;
  title: string;
  author?: string | null;
  siteName?: string | null;
  publishedAt?: string | null;
  excerpt?: string | null;
  contentMarkdown: string;
  contentHtml?: string | null;
  tags?: string[];
  status?: ArticleStatus;
  sourceType?: ArticleSourceType;
  images?: ClipImageCandidate[];
}

export interface ArticleSummary {
  readonly trashGeneration: string;
  clipFrozenAt?: number | null;
  mediaPinnedAt?: number | null;
  readonly displayTitle: string;
  readonly displayExcerpt: string;
  contentRevision: number;
  id: string;
  canonicalUrl: string;
  originalUrl: string;
  title: string;
  author: string | null;
  siteName: string | null;
  publishedAt: string | null;
  clippedAt: number;
  updatedAt: number;
  status: ArticleStatus;
  sourceType: ArticleSourceType;
  excerpt: string;
  wordCount: number;
  readingTimeMin: number;
  tags: string[];
  leadImageHash: string | null;
  isStarred: boolean;
  scrollProgress: number;
  highlightCount: number;
}

export interface ArticleDetail extends ArticleSummary {
  contentMarkdown: string;
  contentHtml: string;
  mediaMap: Record<string, MediaAssetRef>;
  obsidianArticlePath: string | null;
  obsidianNotesPath: string | null;
  obsidianSyncedAt: number | null;
}

export interface MediaAssetRef {
  sha256: string;
  originalUrl: string;
  mimeType: string;
  width: number;
  height: number;
  previewUrl: string;
  originalLocalUrl: string;
  picgoUrl: string | null;
}

export interface HighlightItem {
  readonly trashGeneration: string;
  id: string;
  articleId: string;
  articleTitle?: string;
  readonly articleDisplayTitle: string;
  articleUrl?: string;
  color: HighlightColor;
  quote: string;
  prefix: string;
  suffix: string;
  paragraphIndex: number;
  endParagraphIndex: number;
  startOffset: number;
  endOffset: number;
  note: string;
  tags: string[];
  createdAt: number;
  updatedAt: number;
}

export interface CreateHighlightInput {
  articleId: string;
  color: HighlightColor;
  quote: string;
  prefix: string;
  suffix: string;
  paragraphIndex: number;
  endParagraphIndex?: number;
  startOffset: number;
  endOffset: number;
  note?: string;
  tags?: string[];
  expectedContentRevision: number;
}

export interface UpdateHighlightInput {
  id: string;
  color?: HighlightColor;
  note?: string;
  tags?: string[];
}

export interface ReaderSettings {
  theme: ReaderTheme;
  paperGrain: boolean;
  fontFamily: ReaderFontFamily;
  fontSize: number;
  lineHeight: number;
  contentWidth: number;
  showMarginNotes: boolean;
  obsidianVaultPath: string;
  obsidianClippingsDir: string;
  obsidianHighlightsDir: string;
  imageStrategy: ImageUploadStrategy;
  picgoServerUrl: string;
  picgoUploader: string;
  picgoConfigName: string;
}

export const DEFAULT_READER_SETTINGS: ReaderSettings = {
  theme: "warm",
  paperGrain: true,
  fontFamily: "serif",
  fontSize: 17,
  lineHeight: 1.82,
  contentWidth: 680,
  showMarginNotes: true,
  obsidianVaultPath: "",
  obsidianClippingsDir: "00-收集箱Inbox/Clippings",
  obsidianHighlightsDir: "10-阅读笔记/Highlights",
  imageStrategy: "picgo",
  picgoServerUrl: "http://127.0.0.1:36677/upload",
  picgoUploader: "",
  picgoConfigName: "",
};

export interface ArticleCursor {
  clippedAt: number;
  id: string;
}

export interface ArticleListQuery {
  status?: ArticleStatus | "all" | "starred";
  search?: string;
  tag?: string;
  feedId?: string;
  sourceType?: ArticleSourceType;
  onlySubscribedFeeds?: boolean;
  excludeStress?: boolean;
  cursor?: ArticleCursor | null;
  offset?: number | null;
  limit?: number;
}

export interface ArticleListPage {
  items: ArticleSummary[];
  nextCursor: ArticleCursor | null;
  nextOffset: number | null;
  totalCount: number;
  elapsedMs: number;
}

export interface HighlightListQuery {
  articleId?: string;
  color?: HighlightColor | "all";
  search?: string;
  limit?: number;
  offset?: number;
}

export interface HighlightListPage {
  items: HighlightItem[];
  totalCount: number;
  hasMore: boolean;
  elapsedMs: number;
}

export interface IngestServerStatus {
  running: boolean;
  bindAddr: string;
  tokenPreview: string;
}

export interface PicGoHealthStatus {
  reachable: boolean;
  endpoint: string;
  detail: string;
}

export interface StressSeedResult {
  longArticleId: string;
  articlesCreated: number;
  highlightsCreated: number;
  imagesCreated: number;
  elapsedMs: number;
}

export interface FtsBenchResult {
  queryCount: number;
  p50Ms: number;
  p95Ms: number;
  maxMs: number;
  totalHits: number;
}

export interface WriteBurstResult {
  insertedCount: number;
  elapsedMs: number;
  p95WriteMs: number;
  maxWriteMs: number;
}

export const KUU_EVENTS = {
  TRASH_CHANGED: "kuu://trash-changed",
  ARTICLE_METADATA_UPDATED: "kuu://article-metadata-updated",
  ARTICLE_CLIPPED: "kuu://article-clipped",
  ARTICLE_MEDIA_READY: "kuu://article-media-ready",
  ARTICLE_CONTENT_UPDATED: "kuu://article-content-updated",
  FEED_REFRESHED: "kuu://feed-refreshed",
  WINDOW_HIDDEN: "kuu://window-hidden",
  WINDOW_SHOWN: "kuu://window-shown",
} as const;

export interface ArticleEventPayload {
  clipFrozenAt?: number | null;
  mediaPinnedAt?: number | null;
  readonly trashGeneration: string;
  articleId: string;
}

export interface ArticleContentUpdatedPayload {
  readonly trashGeneration: string;
  articleId: string;
  contentRevision: number;
}

export interface RssStats {
  totalSubscribedArticles: number;
  totalRssArticles: number;
}

export interface FeedRefreshedPayload {
  feedId: string;
  addedCount: number;
  linkedCount: number;
  skippedCount: number;
  notModified: boolean;
  error: string | null;
}

export interface ArticleMediaResponse {
  readonly trashGeneration: string;
  articleId: string;
  contentRevision: number;
  leadImageHash: string | null;
  mediaMap: Record<string, MediaAssetRef>;
}

export interface FeedItem {
  id: string;
  url: string;
  siteUrl: string | null;
  title: string;
  description: string;
  folder: string;
  fetchIntervalMin: number;
  fetchFullText: boolean;
  enabled: boolean;
  lastFetchedAt: number | null;
  lastSuccessAt: number | null;
  lastError: string | null;
  consecutiveErrors: number;
  articleCount: number;
  createdAt: number;
  updatedAt: number;
}

export interface AddFeedInput {
  url: string;
  folder?: string;
  fetchIntervalMin?: number;
  fetchFullText?: boolean;
}

export interface FeedRefreshResult {
  feedId: string;
  feedTitle: string;
  addedCount: number;
  linkedCount: number;
  skippedCount: number;
  notModified: boolean;
  mediaQueuedCount: number;
  error: string | null;
}

export interface AddFeedResponse {
  feed: FeedItem;
  alreadySubscribed: boolean;
  initialRefresh: FeedRefreshResult | null;
}

export interface UpdateFeedPatch {
  title?: string;
  folder?: string;
  fetchIntervalMin?: number;
  fetchFullText?: boolean;
  enabled?: boolean;
}

export interface OpmlImportResult {
  importedCount: number;
  skippedDuplicateCount: number;
  invalidCount: number;
  errors: string[];
}

export interface FullTextFetchResult {
  article: ArticleDetail;
  upgraded: boolean;
  reason: string | null;
  mediaQueuedCount: number;
}

export interface TrashItem {
  id: string;
  title: string;
  site: string | null;
  trashedAt: number | null;
  trashGeneration: string;
  highlights: number;
  notes: number;
  subscribed: boolean;
  confirmation: string;
}
export type Metadata = Pick<
  ArticleSummary,
  | "trashGeneration"
  | "contentRevision"
  | "clipFrozenAt"
  | "mediaPinnedAt"
  | "author"
  | "siteName"
  | "publishedAt"
  | "tags"
>;
export type Artifact = { artifactId: string; name: string };
export interface PlatformAdapter {
  createBackup(): Promise<Artifact>;
  exportMarkdown(article: ArticleDetail): Promise<Artifact>;
  revealArtifact(artifactId: string): Promise<void>;
  readonly mode: "tauri" | "web-mock";
  listArticles(query: ArticleListQuery): Promise<ArticleListPage>;
  getArticle(id: string): Promise<ArticleDetail | null>;
  getArticleMedia(id: string): Promise<ArticleMediaResponse | null>;
  createClip(
    payload: ClipPayload
  ): Promise<{ article: ArticleDetail; deduplicated: boolean; preservedUserEdits?: boolean }>;
  updateArticle(
    id: string,
    patch: {
      title?: string;
      status?: ArticleStatus;
      isStarred?: boolean;
      tags?: string[];
      scrollProgress?: number;
    },
    expectedTrashGeneration: string
  ): Promise<ArticleDetail>;
  getMetadata(id: string): Promise<Metadata | null>;
  deletePreview(id: string, expectedTrashGeneration: string): Promise<TrashItem>;
  deleteArticle(item: TrashItem): Promise<TrashItem>;
  restoreArticle(id: string, expectedTrashGeneration: string): Promise<void>;
  listTrash(cursor: [number, string] | null): Promise<TrashItem[]>;
  purgeTrash(items: TrashItem[]): Promise<number>;
  listHighlights(query: HighlightListQuery): Promise<HighlightListPage>;
  createHighlight(
    input: CreateHighlightInput,
    expectedTrashGeneration: string
  ): Promise<HighlightItem>;
  updateHighlight(
    input: UpdateHighlightInput,
    expectedTrashGeneration: string
  ): Promise<HighlightItem>;
  deleteHighlight(id: string, expectedTrashGeneration: string): Promise<boolean>;
  listFeeds(): Promise<FeedItem[]>;
  getRssStats(): Promise<RssStats>;
  addFeed(input: AddFeedInput): Promise<AddFeedResponse>;
  updateFeed(id: string, patch: UpdateFeedPatch): Promise<FeedItem>;
  deleteFeed(id: string): Promise<void>;
  refreshFeed(id: string): Promise<FeedRefreshResult>;
  refreshAllFeeds(): Promise<FeedRefreshResult[]>;
  fetchArticleFullText(
    id: string,
    expectedContentRevision: number,
    expectedTrashGeneration: string
  ): Promise<FullTextFetchResult>;
  fetchArticleFullTextAuto(
    id: string,
    expectedContentRevision: number,
    expectedTrashGeneration: string
  ): Promise<FullTextFetchResult>;
  importOpml(xmlContent: string): Promise<OpmlImportResult>;
  exportOpml(): Promise<string>;
  getSettings(): Promise<ReaderSettings>;
  updateSettings(patch: Partial<ReaderSettings>): Promise<ReaderSettings>;
  getIngestStatus(): Promise<IngestServerStatus>;
  copyIngestToken(): Promise<void>;
  clearClipboard(): Promise<void>;
  openExternalUrl(url: string): Promise<void>;
  checkPicGo(endpointOverride?: string): Promise<PicGoHealthStatus>;
  seedStressDataset(): Promise<StressSeedResult>;
  clearStressDataset(): Promise<{ removedArticles: number }>;
  runFtsBenchmark(): Promise<FtsBenchResult>;
  runWriteBurstBenchmark(): Promise<WriteBurstResult>;
}
