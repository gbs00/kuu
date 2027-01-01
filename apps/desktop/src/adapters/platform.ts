import { trimNote } from "../lib/articleDisplay";
import { isInternalSource, publicSource } from "../lib/articleDisplay";
import { invoke } from "@tauri-apps/api/core";
import {
  DEFAULT_READER_SETTINGS,
  canonicalizeUrl,
  estimateReadingStats,
  type AddFeedInput,
  type AddFeedResponse,
  type Artifact,
  type TrashItem,
  type Metadata,
  type ArticleCursor,
  type ArticleDetail,
  type ArticleListPage,
  type ArticleListQuery,
  type ArticleMediaResponse,
  type ArticleSummary,
  type ClipPayload,
  type CreateHighlightInput,
  type FeedItem,
  type FeedRefreshResult,
  type FtsBenchResult,
  type FullTextFetchResult,
  type HighlightItem,
  type HighlightListPage,
  type HighlightListQuery,
  type IngestServerStatus,
  type OpmlImportResult,
  type PicGoHealthStatus,
  type PlatformAdapter,
  type ReaderSettings,
  type RssStats,
  type StressSeedResult,
  type UpdateFeedPatch,
  type UpdateHighlightInput,
  type WriteBurstResult,
} from "@kuu/shared";

export function isTauriRuntime(): boolean {
  return (
    typeof window !== "undefined" &&
    ("__TAURI_INTERNALS__" in window || "__TAURI__" in window)
  );
}

class TauriPlatformAdapter implements PlatformAdapter {
  readonly mode = "tauri" as const;

  listArticles(query: ArticleListQuery): Promise<ArticleListPage> {
    return invoke<ArticleListPage>("list_articles", { query });
  }

  getArticle(id: string): Promise<ArticleDetail | null> {
    return invoke<ArticleDetail | null>("get_article", { id });
  }

  getArticleMedia(id: string): Promise<ArticleMediaResponse | null> {
    return invoke<ArticleMediaResponse | null>("get_article_media", { id });
  }

  createClip(
    payload: ClipPayload
  ): Promise<{ article: ArticleDetail; deduplicated: boolean; preservedUserEdits?: boolean }> {
    return invoke<{
      article: ArticleDetail;
      deduplicated: boolean;
      preservedUserEdits?: boolean;
    }>("create_clip", { payload });
  }

  updateArticle(
    id: string,
    patch: {
      title?: string;
      status?: "inbox" | "library" | "archive";
      isStarred?: boolean;
      tags?: string[];
      scrollProgress?: number;
    },
    expectedTrashGeneration: string
  ): Promise<ArticleDetail> {
    return invoke<ArticleDetail>("update_article", { id, patch, expectedTrashGeneration });
  }

  getMetadata(id: string) {
    return invoke<Metadata | null>("get_article_metadata", { id });
  }
  createBackup() {
    return invoke<Artifact>("create_local_backup");
  }
  exportMarkdown(article: ArticleDetail) {
    return invoke<Artifact>("export_article_markdown", {
      id: article.id,
      expectedTrashGeneration: article.trashGeneration,
      contentRevision: article.contentRevision,
    });
  }
  revealArtifact(artifactId: string) {
    return invoke<void>("reveal_export_artifact", { artifactId });
  }
  deletePreview(id: string, expectedTrashGeneration: string) {
    return invoke<TrashItem>("delete_preview", { id, expectedTrashGeneration });
  }
  deleteArticle(item: TrashItem) {
    return invoke<TrashItem>("delete_article", { item });
  }
  restoreArticle(id: string, expectedTrashGeneration: string) {
    return invoke<void>("restore_article", { id, expectedTrashGeneration });
  }
  listTrash(cursor: [number, string] | null) {
    return invoke<TrashItem[]>("list_trashed_articles", { cursor });
  }
  purgeTrash(items: TrashItem[]) {
    return items.length === 1
      ? invoke<number>("purge_article", { item: items[0] })
      : invoke<number>("empty_trash", { items });
  }

  listHighlights(query: HighlightListQuery): Promise<HighlightListPage> {
    return invoke<HighlightListPage>("list_highlights", { query });
  }

  createHighlight(
    input: CreateHighlightInput,
    expectedTrashGeneration: string
  ): Promise<HighlightItem> {
    return invoke<HighlightItem>("create_highlight", { input, expectedTrashGeneration });
  }

  updateHighlight(
    input: UpdateHighlightInput,
    expectedTrashGeneration: string
  ): Promise<HighlightItem> {
    return invoke<HighlightItem>("update_highlight", { input, expectedTrashGeneration });
  }

  deleteHighlight(id: string, expectedTrashGeneration: string): Promise<boolean> {
    return invoke<boolean>("delete_highlight", { id, expectedTrashGeneration });
  }

  listFeeds(): Promise<FeedItem[]> {
    return invoke<FeedItem[]>("list_feeds");
  }

  getRssStats(): Promise<RssStats> {
    return invoke<RssStats>("get_rss_stats");
  }

  addFeed(input: AddFeedInput): Promise<AddFeedResponse> {
    return invoke<AddFeedResponse>("add_feed", { input });
  }

  updateFeed(id: string, patch: UpdateFeedPatch): Promise<FeedItem> {
    return invoke<FeedItem>("update_feed", { id, patch });
  }

  deleteFeed(id: string): Promise<void> {
    return invoke<void>("delete_feed", { id });
  }

  refreshFeed(id: string): Promise<FeedRefreshResult> {
    return invoke<FeedRefreshResult>("refresh_feed", { id });
  }

  refreshAllFeeds(): Promise<FeedRefreshResult[]> {
    return invoke<FeedRefreshResult[]>("refresh_all_feeds");
  }

  fetchArticleFullText(
    id: string,
    expectedContentRevision: number,
    expectedTrashGeneration: string
  ): Promise<FullTextFetchResult> {
    return invoke<FullTextFetchResult>("fetch_article_full_text", {
      id,
      expectedContentRevision,
      expectedTrashGeneration,
    });
  }

  fetchArticleFullTextAuto(
    id: string,
    expectedContentRevision: number,
    expectedTrashGeneration: string
  ): Promise<FullTextFetchResult> {
    return invoke<FullTextFetchResult>("fetch_article_full_text_auto", {
      id,
      expectedContentRevision,
      expectedTrashGeneration,
    });
  }

  importOpml(xmlContent: string): Promise<OpmlImportResult> {
    return invoke<OpmlImportResult>("import_opml", { xmlContent });
  }

  exportOpml(): Promise<string> {
    return invoke<string>("export_opml");
  }

  getSettings(): Promise<ReaderSettings> {
    return invoke<ReaderSettings>("get_settings");
  }

  updateSettings(patch: Partial<ReaderSettings>): Promise<ReaderSettings> {
    return invoke<ReaderSettings>("update_settings", { patch });
  }

  getIngestStatus(): Promise<IngestServerStatus> {
    return invoke<IngestServerStatus>("get_ingest_status");
  }

  copyIngestToken(): Promise<void> {
    return invoke<void>("copy_ingest_token");
  }

  clearClipboard(): Promise<void> {
    return invoke<void>("clear_clipboard");
  }

  openExternalUrl(url: string): Promise<void> {
    return invoke<void>("open_external_url", { url });
  }

  checkPicGo(endpointOverride?: string): Promise<PicGoHealthStatus> {
    return invoke<PicGoHealthStatus>("check_picgo", {
      endpoint: endpointOverride ?? null,
    });
  }

  seedStressDataset(): Promise<StressSeedResult> {
    return invoke<StressSeedResult>("seed_stress_dataset");
  }

  clearStressDataset(): Promise<{ removedArticles: number }> {
    return invoke<{ removedArticles: number }>("clear_stress_dataset");
  }

  runFtsBenchmark(): Promise<FtsBenchResult> {
    return invoke<FtsBenchResult>("run_fts_benchmark");
  }

  runWriteBurstBenchmark(): Promise<WriteBurstResult> {
    return invoke<WriteBurstResult>("run_write_burst_benchmark");
  }
}

function escapeXmlAttr(value: string): string {
  return value
    .replace(/&/g, "&amp;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&apos;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

function clampFetchInterval(intervalMin?: number): number {
  if (intervalMin === undefined || Number.isNaN(intervalMin)) return 30;
  return Math.max(5, Math.min(1440, Math.round(intervalMin)));
}

/**
 * Mirrors Rust `db::strip_markdown_to_visible_text` (strict O(n) single-pass stack matching +
 * difference array, zero quadratic backtracking):
 * - Strips Markdown images `![alt](...)` (including `<url>` and balanced parens)
 * - Strips Markdown link destinations `[label](...)` while keeping `label`
 * - Strips autolinks `<http(s)://...>` and bare `http(s)://...` URLs
 * - Strips Markdown formatting punctuation
 */
export function stripMarkdownToVisibleText(markdown: string): string {
  const len = markdown.length;

  // Pass 1 (O(n)): Match `(...)` destinations on each line (including `(<...>)`).
  const parenMatch = new Map<number, number>();
  const parenStack: number[] = [];
  let i = 0;
  while (i < len) {
    const ch = markdown[i];
    if (ch === "\\" && i + 1 < len) {
      i += 2;
      continue;
    }
    if (ch === "\n") {
      parenStack.length = 0;
    } else if (ch === "(") {
      let p = i + 1;
      while (p < len && (markdown[p] === " " || markdown[p] === "\t")) {
        p += 1;
      }
      if (p < len && markdown[p] === "<") {
        let q = p + 1;
        while (q < len && markdown[q] !== ">" && markdown[q] !== "\n") {
          q += 1;
        }
        if (q < len && markdown[q] === ">") {
          q += 1;
          while (q < len && markdown[q] !== ")" && markdown[q] !== "\n") {
            q += 1;
          }
          if (q < len && markdown[q] === ")") {
            parenMatch.set(i, q);
            i = q + 1;
            continue;
          }
        }
        parenStack.length = 0;
        i = q;
        continue;
      }
      parenStack.push(i);
    } else if (ch === ")") {
      const openP = parenStack.pop();
      if (openP !== undefined) {
        parenMatch.set(openP, i);
      }
    }
    i += 1;
  }

  // Pass 2 (O(n)): Match `[` / `]` brackets within paragraphs and mark stripped ranges via difference array.
  const diff = new Int32Array(len + 1);
  const bracketStack: Array<{ idx: number; isImage: boolean }> = [];
  let j = 0;
  while (j < len) {
    const ch = markdown[j];
    if (ch === "\\" && j + 1 < len) {
      j += 2;
      continue;
    }
    if (ch === "\n" && j + 1 < len && markdown[j + 1] === "\n") {
      bracketStack.length = 0;
    } else if (ch === "[") {
      bracketStack.push({ idx: j, isImage: j > 0 && markdown[j - 1] === "!" });
    } else if (ch === "]") {
      const open = bracketStack.pop();
      if (open) {
        const closeP = parenMatch.get(j + 1);
        if (closeP !== undefined) {
          if (open.isImage) {
            diff[open.idx - 1] += 1;
            diff[closeP + 1] -= 1;
          } else {
            diff[open.idx] += 1;
            diff[open.idx + 1] -= 1;
            diff[j] += 1;
            diff[closeP + 1] -= 1;
          }
        }
      }
    }
    j += 1;
  }

  // Pass 3 (O(n)): Apply difference-array mask preserving surrogate pairs.
  let stage1 = "";
  let activeStrip = 0;
  let lastWasStripped = false;
  for (let k = 0; k < len; ) {
    const cp = markdown.codePointAt(k)!;
    const chLen = cp > 0xffff ? 2 : 1;
    let strippedHere = false;
    for (let d = 0; d < chLen; d++) {
      activeStrip += diff[k + d];
      if (activeStrip > 0) strippedHere = true;
    }
    if (strippedHere) {
      if (!lastWasStripped) {
        stage1 += " ";
        lastWasStripped = true;
      }
    } else {
      stage1 += markdown.slice(k, k + chLen);
      lastWasStripped = false;
    }
    k += chLen;
  }

  // Pass 4 (O(n)): Strip autolinks `<http(s)://...>` and bare `http(s)://...` URLs + Markdown punctuation.
  const PUNCT_SET = new Set(["#", "*", "_", "`", "~", ">", "-", "|", "[", "]", "(", ")", "<"]);
  let out = "";
  let pos = 0;
  const sLen = stage1.length;
  while (pos < sLen) {
    if (stage1.startsWith("<http://", pos) || stage1.startsWith("<https://", pos)) {
      let end = pos;
      while (end < sLen && stage1[end] !== ">" && !/\s/.test(stage1[end])) {
        end += 1;
      }
      if (end < sLen) {
        pos = stage1[end] === ">" ? end + 1 : end;
        out += " ";
        continue;
      }
      break;
    }
    if (stage1.startsWith("http://", pos) || stage1.startsWith("https://", pos)) {
      let end = pos;
      while (
        end < sLen &&
        !/\s/.test(stage1[end]) &&
        stage1[end] !== ">" &&
        stage1[end] !== ")" &&
        stage1[end] !== "]" &&
        stage1[end] !== '"' &&
        stage1[end] !== "'"
      ) {
        end += 1;
      }
      out += " ";
      pos = end;
      continue;
    }
    const cp = stage1.codePointAt(pos)!;
    const chLen = cp > 0xffff ? 2 : 1;
    const ch = stage1.slice(pos, pos + chLen);
    out += PUNCT_SET.has(ch) ? " " : ch;
    pos += chLen;
  }

  return out;
}

/**
 * Mirrors Rust `db::is_significantly_richer_content`:
 * requires visible chars > oldChars, visible words >= oldWords, and joint growth gate
 * `(newWords > oldWords + 20 && newWords * 10 >= oldWords * 12) ||
 *  (newChars > oldChars + 80 && newChars * 10 >= oldChars * 12)`.
 */
export function isSignificantlyRicherContent(oldMd: string, newMd: string): boolean {
  const oldVisible = stripMarkdownToVisibleText(oldMd);
  const newVisible = stripMarkdownToVisibleText(newMd);
  const oldChars = Array.from(oldVisible).filter((c) => !/\s/.test(c)).length;
  const newChars = Array.from(newVisible).filter((c) => !/\s/.test(c)).length;
  if (newChars === 0 || newChars <= oldChars) {
    return false;
  }

  const oldWords = estimateReadingStats(oldVisible).wordCount;
  const newWords = estimateReadingStats(newVisible).wordCount;
  if (newWords < oldWords) {
    return false;
  }

  const wordsRicher = newWords > oldWords + 20 && newWords * 10 >= oldWords * 12;
  const charsRicher = newChars > oldChars + 80 && newChars * 10 >= oldChars * 12;
  return wordsRicher || charsRicher;
}

function canonicalFeedKey(rawUrl: string): string {
  const trimmed = rawUrl.trim();
  const parsed = new URL(trimmed);
  if (isInternalSource(parsed)) throw new Error("内部剪存地址不能用作外部来源");
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("仅支持 http/https 订阅源地址");
  }
  if (parsed.username || parsed.password) {
    throw new Error("订阅源地址不能包含内嵌认证凭据");
  }
  parsed.hash = "";
  parsed.hostname = parsed.hostname.toLowerCase();
  if (
    (parsed.protocol === "http:" && parsed.port === "80") ||
    (parsed.protocol === "https:" && parsed.port === "443")
  ) {
    parsed.port = "";
  }
  return parsed.toString();
}

function visibleText(markdown: string): string {
  let head = markdown;
  const image = head.lastIndexOf("![");
  if (image >= 0) {
    const destination = head.indexOf("](", image);
    if (destination < 0 || head.indexOf(")", destination) < 0) head = head.slice(0, image);
  }
  const link = head.lastIndexOf("](");
  if (link >= 0 && head.indexOf(")", link) < 0) head = head.slice(0, link);
  return stripMarkdownToVisibleText(head);
}

function collapse(text: string, limit: number): string {
  return Array.from(text.trim().replace(/\s+/g, " ")).slice(0, limit).join("");
}

function projection(title: string, excerpt: string, markdown: string) {
  const bytes = new Uint8Array(8192);
  const { written } = new TextEncoder().encodeInto(markdown, bytes);
  const prefix = new TextDecoder().decode(bytes.subarray(0, written));
  const visible = visibleText(prefix);
  const untitled = (s: string) => !s.trim() || s.trim() === "无标题文章";
  const first = visible.split("\n").map((s) => s.trim()).find((s) => !untitled(s)) ?? "";
  const sentence = first.match(/^[^。！？.!?]*[。！？.!?]?/)?.[0] ?? "";
  const fallback = collapse(sentence, 48) || (prefix.includes("![") ? "图片文章" : "无标题文章");
  return {
    displayTitle: untitled(title) ? fallback : title,
    displayExcerpt: collapse(visibleText(excerpt), 220) || collapse(visible, 220),
  };
}

export interface WebMockPlatformOptions {
  sampleFeedMarkdown?: string;
  synthesizeFullText?: (article: ArticleDetail) => string;
}

class WebMockPlatformAdapter implements PlatformAdapter {
  readonly mode = "web-mock" as const;
  private trash = new Map<string, number>();
  private articles: (ArticleDetail & { isStress?: boolean })[] = [];
  private highlights: HighlightItem[] = [];
  private feeds: FeedItem[] = [];
  // The simulated feed keeps its original XML item independently of local copies.
  private feedSamples = new Map<string, ArticleDetail>();
  private feedEntries = new Map<string, Set<string>>();
  private userEditedArticleIds = new Set<string>();
  private feedSeq = 1;
  private settings: ReaderSettings = { ...DEFAULT_READER_SETTINGS };
  private readonly synthesizeFullText: (article: ArticleDetail) => string;

  constructor(private readonly options: WebMockPlatformOptions = {}) {
    this.synthesizeFullText =
      options.synthesizeFullText ??
      ((art) =>
        `${art.contentMarkdown}\n\n## 深入阅读\n\n阅读一篇长文时，可以先浏览小标题，想一想作者试图回答什么问题。回到正文，再把最能说明观点的句子标出来，记下自己的疑问。隔几天重读这些批注，往往能发现之前忽略的联系，也能更清楚地表达自己的想法。`);
    const now = Date.now();
    const md = `# 欢迎来到 Kuu

> 在这里，给值得细读的文章留一点时间。

## 划词高亮

选中这一句话的任意片段，即可高亮或写下批注。`;
    const stats = estimateReadingStats(md);
    const id = "welcome-mock-1";
    this.articles.push({
      id,
      canonicalUrl: "https://kuu.local/welcome",
      originalUrl: "https://kuu.local/welcome",
      title: "欢迎来到 Kuu · 本地优先的静心阅读空间",
      displayTitle: "欢迎来到 Kuu · 本地优先的静心阅读空间",
      displayExcerpt: "将信息流留在门外，把值得细读的文字与思考留在这里。",
      author: "Kuu",
      siteName: "kuu.local",
      publishedAt: "2026-12-27",
      clippedAt: now,
      updatedAt: now,
      status: "inbox",
      sourceType: "manual",
      excerpt: "将信息流留在门外，把值得细读的文字与思考留在这里。",
      wordCount: stats.wordCount,
      readingTimeMin: stats.readingTimeMin,
      tags: ["指南", "禅意"],
      leadImageHash: null,
      isStarred: true,
      scrollProgress: 0,
      highlightCount: 1,
      contentMarkdown: md,
      contentHtml: "",
      contentRevision: 1,
      trashGeneration: "0",
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    });
    this.highlights.push({
      id: "hl-mock-1",
      articleId: id,
      trashGeneration: "0",
      articleDisplayTitle: "欢迎来到 Kuu · 本地优先的静心阅读空间",
      articleTitle: "欢迎来到 Kuu · 本地优先的静心阅读空间",
      articleUrl: "https://kuu.local/welcome",
      color: "amber",
      quote: "选中这一句话的任意片段，即可高亮或写下批注。",
      prefix: "",
      suffix: "",
      paragraphIndex: 3,
      endParagraphIndex: 3,
      startOffset: 0,
      endOffset: "选中这一句话的任意片段，即可高亮或写下批注。".length,
      note: "记下今天的想法。",
      tags: ["架构"],
      createdAt: now,
      updatedAt: now,
    });
  }

  private visibleArticle(id: string) {
    return this.articles.find((a) => !a.isStress && !this.trash.has(a.id) && a.id === id);
  }

  private countFeedArticles(feedId: string): number {
    const ids = this.feedEntries.get(feedId);
    if (!ids) return 0;
    let count = 0;
    for (const art of this.articles) {
      if (!art.isStress && !this.trash.has(art.id) && ids.has(art.id)) count += 1;
    }
    return count;
  }

  private isInAnySubscribedFeed(articleId: string): boolean {
    for (const feed of this.feeds) {
      if (this.feedEntries.get(feed.id)?.has(articleId)) {
        return true;
      }
    }
    return false;
  }

  async listArticles(query: ArticleListQuery): Promise<ArticleListPage> {
    const t0 = performance.now();
    const status = query.status || "inbox";
    const search = (query.search || "").trim().toLowerCase();
    const limit = Math.max(1, query.limit ?? 60);

    const filtered = this.articles
      .filter((a) => {
        if (a.isStress || this.trash.has(a.id)) {
          return false;
        }
        if (status === "starred") {
          if (!a.isStarred) return false;
        } else if (status !== "all" && a.status !== status) {
          return false;
        }
        if (query.tag && !a.tags.includes(query.tag)) {
          return false;
        }
        if (query.sourceType && a.sourceType !== query.sourceType) {
          return false;
        }
        if (query.feedId) {
          if (!this.feedEntries.get(query.feedId)?.has(a.id)) return false;
        }
        if (query.onlySubscribedFeeds) {
          if (!this.isInAnySubscribedFeed(a.id)) return false;
        }
        if (search) {
          return (
            a.title.toLowerCase().includes(search) ||
            a.excerpt.toLowerCase().includes(search) ||
            a.contentMarkdown.toLowerCase().includes(search)
          );
        }
        return true;
      })
      .sort((a, b) => {
        if (b.clippedAt !== a.clippedAt) return b.clippedAt - a.clippedAt;
        return b.id.localeCompare(a.id);
      });

    const summaries: ArticleSummary[] = filtered.map((a) => ({
      ...a,
      highlightCount: this.highlights.filter((h) => h.articleId === a.id).length,
    }));

    const totalCount = summaries.length;

    if (search || (query.offset !== undefined && query.offset !== null)) {
      const offset = Math.max(0, query.offset ?? 0);
      const pageItems = summaries.slice(offset, offset + limit);
      const nextOffset = offset + pageItems.length < totalCount ? offset + pageItems.length : null;
      return {
        items: pageItems,
        nextCursor: null,
        nextOffset,
        totalCount,
        elapsedMs: performance.now() - t0,
      };
    }

    let windowed = summaries;
    if (query.cursor) {
      const cursor = query.cursor;
      windowed = summaries.filter(
        (a) =>
          a.clippedAt < cursor.clippedAt ||
          (a.clippedAt === cursor.clippedAt && a.id.localeCompare(cursor.id) < 0)
      );
    }

    const pageItems = windowed.slice(0, limit);
    let nextCursor: ArticleCursor | null = null;
    if (windowed.length > limit && pageItems.length > 0) {
      const last = pageItems[pageItems.length - 1];
      nextCursor = { clippedAt: last.clippedAt, id: last.id };
    }

    return {
      items: pageItems,
      nextCursor,
      nextOffset: null,
      totalCount,
      elapsedMs: performance.now() - t0,
    };
  }

  async getArticle(id: string): Promise<ArticleDetail | null> {
    const found = this.articles.find((a) => !a.isStress && !this.trash.has(a.id) && a.id === id);
    return found ? { ...found, mediaMap: { ...found.mediaMap } } : null;
  }

  async getArticleMedia(id: string): Promise<ArticleMediaResponse | null> {
    const found = this.articles.find((a) => !a.isStress && !this.trash.has(a.id) && a.id === id);
    if (!found) return null;
    return {
      articleId: found.id,
      trashGeneration: found.trashGeneration,
      contentRevision: found.contentRevision,
      leadImageHash: found.leadImageHash,
      mediaMap: { ...found.mediaMap },
    };
  }

  async createClip(
    payload: ClipPayload
  ): Promise<{ article: ArticleDetail; deduplicated: boolean; preservedUserEdits?: boolean }> {
    if (
      payload.status != null &&
      !(["inbox", "library", "archive"] as string[]).includes(payload.status)
    )
      throw new Error("无效的文章状态");
    if (payload.sourceType != null && payload.sourceType !== "manual")
      throw new Error("此入口不支持指定的剪存来源");
    if ("forceOverwrite" in payload && payload.forceOverwrite)
      throw new Error("已保存的原文不能覆盖");
    const raw = payload.url.trim();
    if (raw && (!/^https?:\/\//i.test(raw) || !publicSource(raw))) {
      throw new Error("请填写有效的 HTTP 或 HTTPS 网址，或留空");
    }
    const canonicalUrl = raw ? canonicalizeUrl(raw) : "kuu-local:manual/" + crypto.randomUUID();
    const existing = this.articles.find(
      (a) => !this.trash.has(a.id) && a.canonicalUrl === canonicalUrl
    );
    const now = Date.now();
    const stats = estimateReadingStats(payload.contentMarkdown);
    if (existing) {
      if (existing.isStress) throw new Error("这个网址暂时无法保存，请换一个网址");
      existing.clipFrozenAt ??= now;
      existing.mediaPinnedAt ??= now;
      existing.author ??= payload.author ?? null;
      existing.siteName ??= payload.siteName ?? null;
      existing.publishedAt ??= payload.publishedAt ?? null;
      existing.tags = Array.from(new Set([...existing.tags, ...(payload.tags ?? [])]));
      return { article: { ...existing, mediaMap: { ...existing.mediaMap } }, deduplicated: true, preservedUserEdits: true };
    }
    const excerpt = Array.from(payload.excerpt?.trim() || "").slice(0, 260).join("") ||
      collapse(visibleText(payload.contentMarkdown), 220);
    const fields = projection(payload.title, excerpt, payload.contentMarkdown);
    const created: ArticleDetail = {
      clipFrozenAt: now,
      mediaPinnedAt: now,
      id: `mock-${now}-${Math.random().toString(36).slice(2, 6)}`,
      canonicalUrl,
      originalUrl: raw,
      title: payload.title,
      author: payload.author ?? null,
      siteName: payload.siteName ?? null,
      publishedAt: payload.publishedAt ?? null,
      clippedAt: now,
      updatedAt: now,
      status: payload.status ?? "inbox",
      sourceType: "manual",
      excerpt,
      ...fields,
      wordCount: stats.wordCount,
      readingTimeMin: stats.readingTimeMin,
      tags: payload.tags ?? [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 0,
      contentMarkdown: payload.contentMarkdown,
      contentHtml: payload.contentHtml ?? "",
      contentRevision: 1,
      trashGeneration: "0",
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    };
    this.articles.unshift(created);
    return { article: { ...created }, deduplicated: false, preservedUserEdits: false };
  }

  async updateArticle(
    id: string,
    patch: {
      title?: string;
      status?: "inbox" | "library" | "archive";
      isStarred?: boolean;
      tags?: string[];
      scrollProgress?: number;
    },
    expectedTrashGeneration: string
  ): Promise<ArticleDetail> {
    const art = this.articles.find((a) => !a.isStress && !this.trash.has(a.id) && a.id === id);
    if (!art) throw new Error("Article not found");
    this.check(art, expectedTrashGeneration);
    if (
      patch.status != null &&
      !(["inbox", "library", "archive"] as string[]).includes(patch.status)
    )
      throw new Error("无效的文章状态");
    if (
      patch.status === "archive" ||
      patch.status === "library" ||
      patch.isStarred ||
      patch.tags ||
      patch.title
    )
      art.mediaPinnedAt ??= Date.now();
    const trimmedTitle = patch.title !== undefined ? patch.title.trim() : undefined;
    const titleChanged = Boolean(trimmedTitle && trimmedTitle !== art.title);
    if (trimmedTitle) {
      art.title = trimmedTitle;
      Object.assign(art, projection(art.title, art.excerpt, art.contentMarkdown));
    }
    if (titleChanged) this.userEditedArticleIds.add(art.id);
    if (patch.status !== undefined) art.status = patch.status;
    if (patch.isStarred !== undefined) art.isStarred = patch.isStarred;
    if (patch.tags !== undefined) art.tags = patch.tags;
    if (patch.scrollProgress !== undefined) {
      art.scrollProgress = Math.max(0, Math.min(1, patch.scrollProgress));
    }
    art.updatedAt = Date.now();
    return { ...art, mediaMap: { ...art.mediaMap } };
  }

  private check(art: ArticleDetail | undefined, g: string) {
    if (!art || typeof g !== "string" || art.trashGeneration !== g)
      throw new Error("StaleGeneration");
  }
  async getMetadata(id: string) {
    return this.visibleArticle(id) ?? null;
  }
  private preview(a: ArticleDetail): TrashItem {
    const hs = this.highlights.filter((h) => h.articleId === a.id);
    return {
      id: a.id,
      title: a.displayTitle,
      site: a.siteName,
      trashedAt: this.trash.get(a.id) ?? null,
      trashGeneration: a.trashGeneration,
      highlights: hs.length,
      notes: hs.filter((h) => trimNote(h.note)).length,
      subscribed: this.isInAnySubscribedFeed(a.id),
      confirmation: JSON.stringify([a.contentRevision, hs.map((h) => [h.id, h.updatedAt, h.note])]),
    };
  }
  async createBackup(): Promise<Artifact> {
    throw new Error("预览环境无法写入文件");
  }
  async exportMarkdown(article: ArticleDetail): Promise<Artifact> {
    this.check(this.visibleArticle(article.id), article.trashGeneration);
    throw new Error("预览环境无法写入文件");
  }
  async revealArtifact(): Promise<void> {
    throw new Error("预览环境无法定位文件");
  }
  async deletePreview(id: string, g: string) {
    const a = this.visibleArticle(id);
    this.check(a, g);
    return this.preview(a!);
  }
  async deleteArticle(item: TrashItem) {
    const a = this.articles.find((a) => a.id === item.id && !a.isStress);
    if (!a) throw new Error("ArticleUnavailable");
    if (this.trash.has(a.id) && BigInt(a.trashGeneration) === BigInt(item.trashGeneration) + 1n)
      return this.preview(a);
    if (this.trash.has(a.id) || JSON.stringify(item) !== JSON.stringify(this.preview(a)))
      throw new Error("TrashChanged");
    this.trash.set(a.id, Date.now());
    Object.assign(a, { trashGeneration: String(BigInt(a.trashGeneration) + 1n) });
    this.highlights = this.highlights.map((h) =>
      h.articleId === a.id ? { ...h, trashGeneration: a.trashGeneration } : h
    );
    return this.preview(a);
  }
  async restoreArticle(id: string, g: string) {
    const a = this.articles.find((a) => a.id === id && !a.isStress && this.trash.has(id));
    this.check(a, g);
    if (this.articles.some((x) => x.canonicalUrl === a!.canonicalUrl && !this.trash.has(x.id)))
      throw new Error("RestoreConflict");
    this.trash.delete(id);
  }
  async listTrash(cursor: [number, string] | null) {
    return this.articles
      .filter((a) => !a.isStress && this.trash.has(a.id))
      .map((a) => this.preview(a))
      .filter(
        (a) =>
          !cursor || a.trashedAt! < cursor[0] || (a.trashedAt === cursor[0] && a.id < cursor[1])
      )
      .sort((a, b) => b.trashedAt! - a.trashedAt! || (a.id < b.id ? 1 : -1))
      .slice(0, 50);
  }
  async purgeTrash(items: TrashItem[]) {
    let n = 0;
    for (const item of items) {
      const a = this.articles.find((a) => !a.isStress && a.id === item.id && this.trash.has(a.id));
      if (!a || JSON.stringify(item) !== JSON.stringify(this.preview(a))) continue;
      this.trash.delete(a.id);
      this.articles = this.articles.filter((x) => x !== a);
      this.highlights = this.highlights.filter((h) => h.articleId !== a.id);
      for (const set of this.feedEntries.values()) set.delete(a.id);
      n++;
    }
    return n;
  }

  async listHighlights(query: HighlightListQuery): Promise<HighlightListPage> {
    const t0 = performance.now();
    const s = (query.search || "").trim().toLowerCase();
    const list = this.highlights.filter((h) => {
      if (!this.visibleArticle(h.articleId)) return false;
      if (query.articleId && h.articleId !== query.articleId) return false;
      if (query.color && query.color !== "all" && h.color !== query.color) return false;
      if (s && !h.quote.toLowerCase().includes(s) && !h.note.toLowerCase().includes(s)) return false;
      return true;
    });
    const offset = query.offset ?? 0;
    const limit = query.limit ?? 200;
    const pageItems = list.slice(offset, offset + limit).map((h) => {
      const article = this.visibleArticle(h.articleId)!;
      return { ...h, articleTitle: article.title, articleDisplayTitle: article.displayTitle };
    });
    return {
      items: pageItems,
      totalCount: list.length,
      hasMore: offset + limit < list.length,
      elapsedMs: performance.now() - t0,
    };
  }

  async createHighlight(
    input: CreateHighlightInput,
    expectedTrashGeneration: string
  ): Promise<HighlightItem> {
    const now = Date.now();
    const art = this.articles.find(
      (a) => !a.isStress && !this.trash.has(a.id) && a.id === input.articleId
    );
    if (!art) {
      throw new Error(`Article not found: ${input.articleId}`);
    }
    this.check(art, expectedTrashGeneration);
    const quote = input.quote.trim();
    if (!quote) {
      throw new Error("Highlight quote must not be empty");
    }
    if (input.expectedContentRevision !== art.contentRevision) {
      throw new Error("文章正文已更新，请重新划词后创建高亮");
    }
    const rawEndParagraph =
      input.endParagraphIndex === undefined ? input.paragraphIndex : input.endParagraphIndex;
    if (
      !Number.isSafeInteger(input.paragraphIndex) ||
      !Number.isSafeInteger(rawEndParagraph) ||
      !Number.isSafeInteger(input.startOffset) ||
      !Number.isSafeInteger(input.endOffset) ||
      input.paragraphIndex < 0 ||
      rawEndParagraph < input.paragraphIndex ||
      input.startOffset < 0 ||
      input.endOffset < 0 ||
      (input.paragraphIndex === rawEndParagraph && input.endOffset <= input.startOffset)
    ) {
      throw new Error("高亮选区范围无效");
    }
    const endParagraphIndex = rawEndParagraph;
    const hasOverlap = this.highlights.some((h) => {
      if (h.articleId !== input.articleId) return false;
      const before =
        h.endParagraphIndex < input.paragraphIndex ||
        (h.endParagraphIndex === input.paragraphIndex && h.endOffset <= input.startOffset);
      const after =
        h.paragraphIndex > endParagraphIndex ||
        (h.paragraphIndex === endParagraphIndex && h.startOffset >= input.endOffset);
      return !before && !after;
    });
    if (hasOverlap) {
      throw new Error("该选区与已有高亮重叠，请直接点击原高亮切换颜色或编辑批注");
    }
    const item: HighlightItem = {
      id: `hl-${now}-${Math.random().toString(36).slice(2, 6)}`,
      articleId: input.articleId,
      articleTitle: art.title,
      trashGeneration: art.trashGeneration,
      articleDisplayTitle: art.displayTitle,
      articleUrl: art.originalUrl,
      color: input.color,
      quote,
      prefix: input.prefix,
      suffix: input.suffix,
      paragraphIndex: input.paragraphIndex,
      endParagraphIndex,
      startOffset: input.startOffset,
      endOffset: input.endOffset,
      note: trimNote((input.note ?? "")),
      tags: input.tags ?? [],
      createdAt: now,
      updatedAt: now,
    };
    art.mediaPinnedAt ??= Date.now();
    this.highlights.push(item);
    return item;
  }

  async updateHighlight(
    input: UpdateHighlightInput,
    expectedTrashGeneration: string
  ): Promise<HighlightItem> {
    const h = this.highlights.find((x) => x.id === input.id && this.visibleArticle(x.articleId));
    if (!h) throw new Error("NotFound");
    this.check(this.visibleArticle(h.articleId), expectedTrashGeneration);
    if (input.color !== undefined) h.color = input.color;
    if (input.note !== undefined) h.note = trimNote(input.note);
    if (input.tags !== undefined) h.tags = input.tags;
    h.updatedAt = Date.now();
    return { ...h };
  }

  async deleteHighlight(id: string, expectedTrashGeneration: string): Promise<boolean> {
    const h = this.highlights.find((x) => x.id === id);
    if (!h) return false;
    this.check(this.visibleArticle(h.articleId), expectedTrashGeneration);
    const before = this.highlights.length;
    this.highlights = this.highlights.filter((x) => x.id !== id || !this.visibleArticle(x.articleId));
    return this.highlights.length < before;
  }

  async listFeeds(): Promise<FeedItem[]> {
    return this.feeds.map((f) => ({
      ...f,
      articleCount: this.countFeedArticles(f.id),
    }));
  }

  async getRssStats(): Promise<RssStats> {
    const subscribedArticleIds = new Set<string>();
    let totalRssArticles = 0;

    for (const art of this.articles) {
      if (art.isStress || this.trash.has(art.id)) {
        continue;
      }
      if (art.sourceType === "rss") {
        totalRssArticles += 1;
      }
      if (this.isInAnySubscribedFeed(art.id)) {
        subscribedArticleIds.add(art.id);
      }
    }

    return {
      totalSubscribedArticles: subscribedArticleIds.size,
      totalRssArticles,
    };
  }

  async addFeed(input: AddFeedInput): Promise<AddFeedResponse> {
    const trimmedUrl = input.url.trim();
    if (!trimmedUrl) {
      throw new Error("请输入订阅源地址");
    }
    const canonical = canonicalFeedKey(trimmedUrl);
    const existing = this.feeds.find((f) => canonicalFeedKey(f.url) === canonical);
    if (existing) {
      return {
        feed: { ...existing, articleCount: this.countFeedArticles(existing.id) },
        alreadySubscribed: true,
        initialRefresh: null,
      };
    }

    const parsed = new URL(trimmedUrl);
    const now = Date.now();
    const id = `feed-mock-${this.feedSeq++}`;
    const title = parsed.hostname.replace(/^www\./, "");
    const feed: FeedItem = {
      id,
      url: trimmedUrl,
      siteUrl: `${parsed.protocol}//${parsed.host}`,
      title,
      description: `${title} RSS 订阅源（浏览器预览模式）`,
      folder: (input.folder || "").trim(),
      fetchIntervalMin: clampFetchInterval(input.fetchIntervalMin),
      fetchFullText: Boolean(input.fetchFullText),
      enabled: true,
      lastFetchedAt: now,
      lastSuccessAt: now,
      lastError: null,
      consecutiveErrors: 0,
      articleCount: 1,
      createdAt: now,
      updatedAt: now,
    };
    this.feeds.push(feed);

    const sampleMd = this.options.sampleFeedMarkdown ?? "来自 " + title + " 的示例订阅文章摘要。";
    const stats = estimateReadingStats(sampleMd);
    const sampleArticleId = `rss-mock-${now}-${this.feedSeq}`;
    const sampleUrl = `${parsed.protocol}//${parsed.host}/posts/sample-${this.feedSeq}`;
    this.articles.unshift({
      id: sampleArticleId,
      canonicalUrl: canonicalizeUrl(sampleUrl),
      originalUrl: sampleUrl,
      title: `${title} · 示例 RSS 条目`,
      displayTitle: `${title} · 示例 RSS 条目`,
      author: title,
      siteName: title,
      publishedAt: new Date(now).toISOString().slice(0, 10),
      clippedAt: now,
      updatedAt: now,
      status: "inbox",
      sourceType: "rss",
      excerpt: `来自 ${title} 的示例订阅文章摘要。`,
      displayExcerpt: `来自 ${title} 的示例订阅文章摘要。`,
      wordCount: stats.wordCount,
      readingTimeMin: stats.readingTimeMin,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 0,
      contentMarkdown: sampleMd,
      contentHtml: "",
      contentRevision: 1,
      trashGeneration: "0",
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    });
    this.feedSamples.set(id, { ...this.articles[0] });
    this.feedEntries.set(id, new Set([sampleArticleId]));

    return {
      feed: { ...feed, articleCount: 1 },
      alreadySubscribed: false,
      initialRefresh: {
        feedId: id,
        feedTitle: feed.title,
        addedCount: 1,
        linkedCount: 0,
        skippedCount: 0,
        notModified: false,
        mediaQueuedCount: 0,
        error: null,
      },
    };
  }

  async updateFeed(id: string, patch: UpdateFeedPatch): Promise<FeedItem> {
    const feed = this.feeds.find((f) => f.id === id);
    if (!feed) throw new Error("未找到订阅源");
    if (patch.title !== undefined) feed.title = patch.title.trim() || feed.title;
    if (patch.folder !== undefined) feed.folder = patch.folder.trim();
    if (patch.fetchIntervalMin !== undefined) {
      feed.fetchIntervalMin = clampFetchInterval(patch.fetchIntervalMin);
    }
    if (patch.fetchFullText !== undefined) feed.fetchFullText = patch.fetchFullText;
    if (patch.enabled !== undefined) feed.enabled = patch.enabled;
    feed.updatedAt = Date.now();
    return { ...feed, articleCount: this.countFeedArticles(feed.id) };
  }

  async deleteFeed(id: string): Promise<void> {
    this.feeds = this.feeds.filter((f) => f.id !== id);
    this.feedEntries.delete(id);
    this.feedSamples.delete(id);
    // Intentionally preserves all articles and highlights!
  }

  async refreshFeed(id: string): Promise<FeedRefreshResult> {
    const feed = this.feeds.find((f) => f.id === id);
    if (!feed) throw new Error("未找到订阅源");
    const now = Date.now();
    feed.lastFetchedAt = now;
    feed.lastSuccessAt = now;
    feed.lastError = null;
    feed.consecutiveErrors = 0;
    feed.updatedAt = now;
    const sample = this.feedSamples.get(id);
    const links = this.feedEntries.get(id);
    let addedCount = 0,
      linkedCount = 0;
    if (sample && links && links.size === 0) {
      const same = this.articles.filter((a) => a.canonicalUrl === sample.canonicalUrl);
      const active = same.find((a) => !a.isStress && !this.trash.has(a.id));
      if (active) {
        links.add(active.id);
        linkedCount = 1;
      } else if (!same.length) {
        const next = { ...sample, id: crypto.randomUUID(), clippedAt: now, updatedAt: now };
        this.articles.unshift(next);
        links.add(next.id);
        addedCount = 1;
      }
    }
    return {
      feedId: feed.id,
      feedTitle: feed.title,
      addedCount,
      linkedCount,
      skippedCount: 0,
      notModified: !addedCount && !linkedCount,
      mediaQueuedCount: 0,
      error: null,
    };
  }

  async refreshAllFeeds(): Promise<FeedRefreshResult[]> {
    const results: FeedRefreshResult[] = [];
    for (const feed of this.feeds) {
      if (!feed.enabled) continue;
      results.push(await this.refreshFeed(feed.id));
    }
    return results;
  }

  async fetchArticleFullText(
    id: string,
    expectedContentRevision: number,
    expectedTrashGeneration: string
  ): Promise<FullTextFetchResult> {
    const art = this.articles.find((a) => !a.isStress && !this.trash.has(a.id) && a.id === id);
    if (!art) throw new Error("未找到文章");
    this.check(art, expectedTrashGeneration);
    if (art.clipFrozenAt && art.sourceType === "rss") throw new Error("ArticleFrozen");
    if (art.sourceType !== "rss") {
      return {
        article: { ...art, mediaMap: { ...art.mediaMap } },
        upgraded: false,
        reason: "仅支持对 RSS 订阅文章抓取全文",
        mediaQueuedCount: 0,
      };
    }
    if (this.userEditedArticleIds.has(id)) {
      return {
        article: { ...art, mediaMap: { ...art.mediaMap } },
        upgraded: false,
        reason: "文章已被剪存或手动编辑，已锁定原文不被覆盖",
        mediaQueuedCount: 0,
      };
    }
    if (this.highlights.some((h) => h.articleId === id)) {
      return {
        article: { ...art, mediaMap: { ...art.mediaMap } },
        upgraded: false,
        reason: "已有高亮，已保留原文",
        mediaQueuedCount: 0,
      };
    }
    if (art.contentRevision !== expectedContentRevision) {
      return {
        article: { ...art, mediaMap: { ...art.mediaMap } },
        upgraded: false,
        reason: "文章正文版本已变更，已返回最新版本",
        mediaQueuedCount: 0,
      };
    }
    const upgradedMd = this.synthesizeFullText(art);
    if (!isSignificantlyRicherContent(art.contentMarkdown, upgradedMd)) {
      return {
        article: { ...art, mediaMap: { ...art.mediaMap } },
        upgraded: false,
        reason: "抓取结果未比现有正文更完整，已保留原文",
        mediaQueuedCount: 0,
      };
    }
    const stats = estimateReadingStats(upgradedMd);
    art.contentMarkdown = upgradedMd;
    art.excerpt = collapse(visibleText(upgradedMd), 220);
    Object.assign(art, projection(art.title, art.excerpt, upgradedMd));
    art.contentRevision += 1;
    art.wordCount = stats.wordCount;
    art.readingTimeMin = stats.readingTimeMin;
    art.updatedAt = Date.now();
    return {
      article: { ...art, mediaMap: { ...art.mediaMap } },
      upgraded: true,
      reason: null,
      mediaQueuedCount: 0,
    };
  }

  async importOpml(xmlContent: string): Promise<OpmlImportResult> {
    if (new TextEncoder().encode(xmlContent).byteLength > 2 * 1024 * 1024) {
      throw new Error("OPML 文件超过 2 MiB 上限");
    }
    const result: OpmlImportResult = {
      importedCount: 0,
      skippedDuplicateCount: 0,
      invalidCount: 0,
      errors: [],
    };
    const entries: Array<{ xmlUrl: string; title: string; folder: string }> = [];

    if (typeof DOMParser !== "undefined") {
      const doc = new DOMParser().parseFromString(xmlContent, "text/xml");
      const walk = (el: Element, folderPath: string) => {
        for (const child of Array.from(el.children)) {
          if (child.tagName.toLowerCase() !== "outline") {
            walk(child, folderPath);
            continue;
          }
          const xmlUrl = (
            child.getAttribute("xmlUrl") ||
            child.getAttribute("xmlurl") ||
            ""
          ).trim();
          const label = (
            child.getAttribute("title") ||
            child.getAttribute("text") ||
            ""
          )
            .trim()
            .slice(0, 128);
          if (xmlUrl) {
            entries.push({ xmlUrl, title: label, folder: folderPath });
          } else {
            const nextFolder = [folderPath, label].filter(Boolean).join("/").slice(0, 128);
            walk(child, nextFolder);
          }
        }
      };
      const body = doc.querySelector("body") ?? doc.documentElement;
      if (body) walk(body, "");
    } else {
      const outlineRe = /<outline\b([^>]*)\/?>/gi;
      let match: RegExpExecArray | null;
      while ((match = outlineRe.exec(xmlContent)) !== null) {
        const attrs = match[1];
        const urlMatch = attrs.match(/\bxmlUrl\s*=\s*["']([^"']+)["']/i);
        if (!urlMatch) continue;
        const titleMatch = attrs.match(/\b(?:title|text)\s*=\s*["']([^"']+)["']/i);
        entries.push({
          xmlUrl: urlMatch[1].trim(),
          title: (titleMatch?.[1] || "").trim().slice(0, 128),
          folder: "",
        });
      }
    }

    for (const entry of entries.slice(0, 500)) {
      try {
        const resp = await this.addFeed({ url: entry.xmlUrl, folder: entry.folder || undefined });
        if (resp.alreadySubscribed) {
          result.skippedDuplicateCount += 1;
        } else {
          if (entry.title) {
            await this.updateFeed(resp.feed.id, { title: entry.title });
          }
          result.importedCount += 1;
        }
      } catch (err) {
        result.invalidCount += 1;
        result.errors.push(
          `${entry.xmlUrl}: ${err instanceof Error ? err.message : String(err)}`
        );
      }
    }
    return result;
  }

  async exportOpml(): Promise<string> {
    const ungrouped: FeedItem[] = [];
    const byFolder = new Map<string, FeedItem[]>();
    for (const f of this.feeds) {
      const folder = f.folder.trim();
      if (!folder) {
        ungrouped.push(f);
      } else {
        const list = byFolder.get(folder) ?? [];
        list.push(f);
        byFolder.set(folder, list);
      }
    }
    const formatFeedLine = (f: FeedItem, indent: string) =>
      `${indent}<outline type="rss" text="${escapeXmlAttr(f.title)}" title="${escapeXmlAttr(
        f.title
      )}" xmlUrl="${escapeXmlAttr(f.url)}"${
        f.siteUrl ? ` htmlUrl="${escapeXmlAttr(f.siteUrl)}"` : ""
      } />`;
    const lines: string[] = [];
    for (const f of ungrouped) {
      lines.push(formatFeedLine(f, "    "));
    }
    for (const [folder, items] of Array.from(byFolder.entries()).sort(([a], [b]) =>
      a.localeCompare(b)
    )) {
      lines.push(
        `    <outline text="${escapeXmlAttr(folder)}" title="${escapeXmlAttr(folder)}">`
      );
      for (const f of items) {
        lines.push(formatFeedLine(f, "      "));
      }
      lines.push("    </outline>");
    }
    return `<?xml version="1.0" encoding="UTF-8"?>\n<opml version="2.0">\n  <head>\n    <title>Kuu Subscriptions</title>\n  </head>\n  <body>\n${lines.join(
      "\n"
    )}\n  </body>\n</opml>\n`;
  }

  async getSettings(): Promise<ReaderSettings> {
    return { ...this.settings };
  }

  async updateSettings(patch: Partial<ReaderSettings>): Promise<ReaderSettings> {
    this.settings = { ...this.settings, ...patch };
    return { ...this.settings };
  }

  async getIngestStatus(): Promise<IngestServerStatus> {
    return {
      running: false,
      bindAddr: "http://127.0.0.1:24781",
      tokenPreview: "web-mock-mode",
    };
  }

  async copyIngestToken(): Promise<void> {
    throw new Error("请在 Tauri 桌面端复制密钥");
  }

  async fetchArticleFullTextAuto(
    id: string,
    expectedContentRevision: number,
    expectedTrashGeneration: string
  ): Promise<FullTextFetchResult> {
    const art = this.articles.find((a) => !a.isStress && !this.trash.has(a.id) && a.id === id);
    if (!art) throw new Error(`Article not found: ${id}`);
    this.check(art, expectedTrashGeneration);
    if (art.clipFrozenAt && art.sourceType === "rss") throw new Error("ArticleFrozen");
    const eligible = this.feeds.some(
      (f) => f.enabled && f.fetchFullText && (this.feedEntries.get(f.id)?.has(id) ?? false)
    );
    if (!eligible) {
      return {
        article: { ...art, mediaMap: { ...art.mediaMap } },
        upgraded: false,
        reason: null,
        mediaQueuedCount: 0,
      };
    }
    return this.fetchArticleFullText(id, expectedContentRevision, expectedTrashGeneration);
  }

  async clearClipboard(): Promise<void> {
    await navigator.clipboard?.writeText("");
  }

  async openExternalUrl(url: string): Promise<void> {
    if (/[\x00-\x1f\x7f]/.test(url)) {
      throw new Error("外部链接包含非法控制字符");
    }
    const trimmed = url.trim();
    if (!trimmed || trimmed.length > 2048) {
      throw new Error("无效的外部链接长度");
    }
    const parsed = new URL(trimmed);
    if (isInternalSource(parsed)) throw new Error("不能打开内部剪存地址");
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      throw new Error("仅允许打开 http / https 链接");
    }
    if (parsed.username || parsed.password) {
      throw new Error("拒绝打开包含内嵌凭据的链接");
    }
    const normalized = parsed.toString();
    if (normalized.length > 2048) {
      throw new Error("无效的外部链接长度");
    }
    if (typeof window !== "undefined") {
      window.open(normalized, "_blank", "noopener,noreferrer");
    }
  }

  async checkPicGo(endpointOverride?: string): Promise<PicGoHealthStatus> {
    return {
      reachable: false,
      endpoint: endpointOverride || this.settings.picgoServerUrl,
      detail: "浏览器预览模式无法检测本机 TCP 端口，请在 Tauri 桌面端检测。",
    };
  }

  async seedStressDataset(): Promise<StressSeedResult> {
    throw new Error("请在 Tauri 2 桌面端运行真实 SQLite + WKWebView 性能压测。");
  }

  async clearStressDataset(): Promise<{ removedArticles: number }> {
    return { removedArticles: 0 };
  }

  async runFtsBenchmark(): Promise<FtsBenchResult> {
    return { queryCount: 0, p50Ms: 0, p95Ms: 0, maxMs: 0, totalHits: 0 };
  }

  async runWriteBurstBenchmark(): Promise<WriteBurstResult> {
    return { insertedCount: 0, elapsedMs: 0, p95WriteMs: 0, maxWriteMs: 0 };
  }
}

export function createWebMockPlatformAdapter(
  options?: WebMockPlatformOptions
): PlatformAdapter {
  return new WebMockPlatformAdapter(options);
}

export const platform: PlatformAdapter = isTauriRuntime()
  ? new TauriPlatformAdapter()
  : createWebMockPlatformAdapter();
