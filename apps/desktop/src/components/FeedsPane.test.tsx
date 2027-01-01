// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  DEFAULT_READER_SETTINGS,
  KUU_EVENTS,
  estimateReadingStats,
  type AddFeedResponse,
  type ArticleDetail,
  type ArticleSummary,
  type FeedItem,
  type FeedRefreshResult,
  type HighlightItem,
  type OpmlImportResult,
} from "@kuu/shared";

type EventCallback = (event: { payload: unknown }) => void;
const tauriEventHandlers = new Map<string, Set<EventCallback>>();

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (eventName: string, handler: EventCallback) => {
    let bucket = tauriEventHandlers.get(eventName);
    if (!bucket) {
      bucket = new Set();
      tauriEventHandlers.set(eventName, bucket);
    }
    bucket.add(handler);
    return () => {
      bucket?.delete(handler);
    };
  }),
}));

import { SettingsModal } from "./SettingsModal";
import { QuickClipModal } from "./QuickClipModal";
import { articleDates, markdownQuote } from "../lib/articleDisplay";
import * as articleList from "./ArticleList.js";
import { App, useReaderSettings } from "../App.js";
import {
  createWebMockPlatformAdapter,
  isSignificantlyRicherContent,
  platform,
  stripMarkdownToVisibleText,
} from "../adapters/platform.js";
import {
  FeedsPane,
  buildFeedArticleListQuery,
  type FeedsPaneProps,
} from "./FeedsPane.js";

class MockResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}

function emitTauriEvent(eventName: string, payload: unknown) {
  const bucket = tauriEventHandlers.get(eventName);
  if (!bucket) return;
  for (const cb of Array.from(bucket)) {
    cb({ payload });
  }
}

function makeFeed(overrides: Partial<FeedItem> = {}): FeedItem {
  return {
    id: "feed-1",
    url: "https://blog.example.com/rss.xml",
    siteUrl: "https://blog.example.com",
    title: "技术周刊",
    description: "深度技术写作",
    folder: "技术",
    fetchIntervalMin: 30,
    fetchFullText: false,
    enabled: true,
    lastFetchedAt: Date.now() - 5 * 60 * 1000,
    lastSuccessAt: Date.now() - 5 * 60 * 1000,
    lastError: null,
    consecutiveErrors: 0,
    articleCount: 12,
    createdAt: 1000,
    updatedAt: 1000,
    ...overrides,
  };
}

function setInputValue(el: HTMLInputElement, value: string) {
  const nativeSetter = Object.getOwnPropertyDescriptor(
    HTMLInputElement.prototype,
    "value"
  )!.set!;
  nativeSetter.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
}

describe("FeedsPane & feed query contract", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT =
      true;
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    tauriEventHandlers.clear();
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("keeps the latest slider value and rolls back rejected writes to the last persisted value", async () => {
    let resolve!: (value: typeof DEFAULT_READER_SETTINGS) => void;
    let reject!: (reason: Error) => void;
    vi.spyOn(platform, "getSettings").mockResolvedValue(DEFAULT_READER_SETTINGS);
    vi.spyOn(platform, "updateSettings")
      .mockImplementationOnce(() => new Promise((done) => { resolve = done; }))
      .mockImplementationOnce(() => new Promise((_, failed) => { reject = failed; }));
    function Harness() {
      const { settings, settingsError, handleUpdateSettings } = useReaderSettings();
      return <button onClick={() => handleUpdateSettings({ fontSize: settings.fontSize + 1 })}>
        {settings.fontSize}{settingsError ? "!" : ""}
      </button>;
    }
    await act(async () => root.render(<Harness />));
    const button = container.querySelector("button")!;
    await act(async () => button.click());
    await act(async () => button.click());
    await act(async () => resolve({ ...DEFAULT_READER_SETTINGS, fontSize: 18 }));
    expect(button.textContent).toBe("19");
    await act(async () => reject(new Error("disk")));
    expect(button.textContent).toBe("18!");
  });

  it("rolls back a failed theme immediately while font size is still saving", async () => {
    let reject!: (reason: Error) => void;
    let save!: (value: typeof DEFAULT_READER_SETTINGS) => void;
    vi.spyOn(platform, "getSettings").mockResolvedValue(DEFAULT_READER_SETTINGS);
    vi.spyOn(platform, "updateSettings")
      .mockImplementationOnce(() => new Promise((_, fail) => { reject = fail; }))
      .mockImplementationOnce(() => new Promise((done) => { save = done; }));
    function Harness() {
      const { settings, handleUpdateSettings } = useReaderSettings();
      return <button onClick={() => {
        void handleUpdateSettings({ theme: "ink" });
        void handleUpdateSettings({ fontSize: 21 });
      }}>{settings.theme}/{settings.fontSize}</button>;
    }
    await act(async () => root.render(<Harness />));
    await act(async () => container.querySelector("button")!.click());
    expect(container.textContent).toBe("ink/21");
    await act(async () => reject(new Error("failed")));
    expect(container.textContent).toBe("warm/21");
    await act(async () => save({ ...DEFAULT_READER_SETTINGS, fontSize: 21 }));
    expect(container.textContent).toBe("warm/21");
  });

  it("retains a duplicate manual draft until the user saves it without a source", async () => {
    const mock = createWebMockPlatformAdapter();
    const url = "https://example.org/first";
    const { article } = await mock.createClip({ url, title: "首版", contentMarkdown: "旧正文" });
    vi.spyOn(platform, "createClip").mockImplementation((payload) => mock.createClip(payload));
    const onClose = vi.fn();
    const onClipped = vi.fn();
    act(() => root.render(<QuickClipModal onClipped={onClipped} onClose={onClose} />));
    const [source, title, tags] = container.querySelectorAll("input");
    const body = container.querySelector("textarea")!;
    const submit = async () => act(async () => {
      container.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    act(() => {
      setInputValue(source, url);
      setInputValue(title, "我的草稿");
      setInputValue(tags, "未完");
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(body, "新正文");
      body.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await submit();
    expect(onClose).not.toHaveBeenCalled();
    expect(onClipped).not.toHaveBeenCalled();
    expect(container.textContent).toContain("已保留原文，若需另存可清空来源网址");
    expect([source.value, title.value, tags.value, body.value]).toEqual([url, "我的草稿", "未完", "新正文"]);
    expect((await mock.getArticle(article.id))?.contentMarkdown).toBe("旧正文");
    act(() => setInputValue(source, ""));
    await submit();
    expect(onClipped).toHaveBeenCalledWith(expect.objectContaining({ originalUrl: "", contentMarkdown: "新正文" }));
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("bounds mock titles by UTF-8 bytes, keeps raw excerpts and rejects internal sources", async () => {
    const mock = createWebMockPlatformAdapter();
    const input = { title: "无标题文章", url: "", contentMarkdown: "无标题文章\n第一句！第二句",
      excerpt: "[摘要](https://example.org)  ![图](img)\n文字" };
    const { article } = await mock.createClip(input);
    expect(article.excerpt).toBe(input.excerpt);
    expect(article.displayExcerpt).toBe("摘要 文字");
    expect(article.displayTitle).toBe("第一句！");
    for (const [contentMarkdown, expected] of [
      [" ".repeat(8191) + "汉字", "无标题文章"],
      [" ".repeat(8189) + "汉字", "汉"],
      ["![图](https://example.org/" + "x".repeat(8192) + ")\n后文", "图片文章"],
    ]) {
      const result = await mock.createClip({ ...input, contentMarkdown });
      expect(result.article.displayTitle).toBe(expected);
    }
    for (const url of ["https://NOTES.KUU.local./12345/?utm_source=x", "kuu-local:manual/abc"]) {
      await expect(mock.createClip({ ...input, url })).rejects.toThrow();
      await expect(mock.openExternalUrl(url)).rejects.toThrow();
    }
  });

  it("opens pairing without PicGo requests and starts manual clips without a placeholder URL", () => {
    const check = vi.spyOn(platform, "checkPicGo");
    act(() => root.render(<SettingsModal ingestStatus={null} onClose={vi.fn()} />));
    expect(check).not.toHaveBeenCalled();
    expect(container.textContent).not.toMatch(/PicGo|Obsidian|0600|X-Kuu-Token|保存设置/);
    act(() => root.render(<QuickClipModal onClipped={vi.fn()} onClose={vi.fn()} />));
    expect(container.querySelector("input")!.value).toBe("");
    expect(container.textContent).toContain("来源网址（选填）");
  });

  it("keeps cross-year dates distinct and hides both generations of manual identifiers in quotes", async () => {
    const mock = createWebMockPlatformAdapter();
    const input = { url: "", title: "无标题文章", contentMarkdown: "首句。下一句", tags: ["__stress__"] };
    const { article } = await mock.createClip(input);
    const second = await mock.createClip(input);
    expect(second.article.id).not.toBe(article.id);
    expect(article.displayTitle).toBe("首句。");
    expect((await mock.listArticles({ excludeStress: false })).items.some((a) => a.id === article.id)).toBe(true);
    for (const originalUrl of [article.canonicalUrl, "https://notes.kuu.local/12345", ""]) {
      const quote = markdownQuote("摘录", { ...article, originalUrl }, "我的批注");
      expect(quote).toContain("首句。");
      expect(quote).not.toMatch(/kuu-local|notes.kuu.local/);
    }
    await expect(mock.createClip({ ...input, sourceType: "rss" })).rejects.toThrow();
    const clippedAt = new Date(2027, 0, 1).getTime();
    const dates = articleDates({ clippedAt, publishedAt: "2026-12-31" }, 2027);
    expect(dates.clipped).toBe("01-01");
    expect(dates.published).toBe("2026-12-31");
    expect(dates.title).toContain("2027-01-01");
    expect(articleDates({ clippedAt, publishedAt: "2026-02-29" }).published).toBe("");
  });

  function renderPane(overrides: Partial<FeedsPaneProps> = {}) {
    const props: FeedsPaneProps = {
      feeds: [makeFeed()],
      rssStats: { totalSubscribedArticles: 12, totalRssArticles: 15 },
      selectedScope: "all_subscribed",
      onSelectScope: vi.fn(),
      onAddFeed: vi.fn(async () => ({
        feed: makeFeed({ id: "feed-new", title: "新订阅" }),
        alreadySubscribed: false,
        initialRefresh: {
          feedId: "feed-new",
          feedTitle: "新订阅",
          addedCount: 3,
          linkedCount: 0,
          skippedCount: 0,
          notModified: false,
          mediaQueuedCount: 1,
          error: null,
        },
      })),
      onUpdateFeed: vi.fn(async (_id, patch) => makeFeed(patch)),
      onDeleteFeed: vi.fn(async () => {}),
      onRefreshFeed: vi.fn(async () => ({
        feedId: "feed-1",
        feedTitle: "技术周刊",
        addedCount: 2,
        linkedCount: 0,
        skippedCount: 0,
        notModified: false,
        mediaQueuedCount: 0,
        error: null,
      })),
      onRefreshAllFeeds: vi.fn(async () => []),
      onImportOpml: vi.fn(async () => ({
        importedCount: 2,
        skippedDuplicateCount: 1,
        invalidCount: 0,
        errors: [],
      })),
      onExportOpml: vi.fn(async () => "<opml version=\"2.0\"></opml>"),
      ...overrides,
    };

    act(() => {
      root.render(<FeedsPane {...props} />);
    });
    return props;
  }

  it("adds a feed via inline form, renders local initial badges with zero <img> tags, and selects new feed", async () => {
    const onSelectScope = vi.fn();
    const onAddFeed = vi.fn(
      async (): Promise<AddFeedResponse> => ({
        feed: makeFeed({ id: "feed-rust", title: "Rust Blog", folder: "语言" }),
        alreadySubscribed: false,
        initialRefresh: {
          feedId: "feed-rust",
          feedTitle: "Rust Blog",
          addedCount: 5,
          linkedCount: 0,
          skippedCount: 0,
          notModified: false,
          mediaQueuedCount: 2,
          error: null,
        },
      })
    );

    renderPane({ onSelectScope, onAddFeed });

    // Strict zero-remote-image CSP compliance: FeedsPane MUST NOT render any <img> favicon
    expect(container.querySelectorAll("img")).toHaveLength(0);
    expect(container.querySelector(".feed-badge")?.textContent).toBe("技");

    const addBtn = container.querySelector('button[aria-label="添加订阅源"]') as HTMLButtonElement;
    act(() => {
      addBtn.click();
    });

    const urlInput = container.querySelector('input[aria-label="订阅源网址"]') as HTMLInputElement;
    const folderInput = container.querySelector('input[aria-label="订阅源分组"]') as HTMLInputElement;
    const fullTextSelect = container.querySelector(
      '.feed-add-form select[aria-label="全文抓取策略"]'
    ) as HTMLSelectElement;
    expect(fullTextSelect).not.toBeNull();
    expect(fullTextSelect.value).toBe("auto");

    act(() => {
      setInputValue(urlInput, "https://blog.rust-lang.org/feed.xml");
      setInputValue(folderInput, "语言");
      const nativeSelectSetter = Object.getOwnPropertyDescriptor(
        HTMLSelectElement.prototype,
        "value"
      )!.set!;
      nativeSelectSetter.call(fullTextSelect, "on");
      fullTextSelect.dispatchEvent(new Event("change", { bubbles: true }));
    });

    const form = container.querySelector(".feed-add-form") as HTMLFormElement;
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      await Promise.resolve();
    });

    expect(onAddFeed).toHaveBeenCalledTimes(1);
    expect(onAddFeed).toHaveBeenCalledWith({
      url: "https://blog.rust-lang.org/feed.xml",
      folder: "语言",
      fetchFullText: true,
    });
    expect(onSelectScope).toHaveBeenCalledWith("feed-rust");
    expect(container.textContent).toContain("已订阅「Rust Blog」（新增 5 篇）");
  });

  it("switches feed scopes and produces exact ArticleListQuery filters without forcing sourceType on concrete feedId", () => {
    const onSelectScope = vi.fn();
    const feed1 = makeFeed({ id: "feed-1", title: "独立博客 A" });
    const feed2 = makeFeed({ id: "feed-2", title: "独立博客 B", folder: "" });

    renderPane({
      feeds: [feed1, feed2],
      selectedScope: "all_subscribed",
      onSelectScope,
    });

    const allRssBtn = container.querySelector('[data-scope="all_rss"]') as HTMLButtonElement;
    const allSubBtn = container.querySelector('[data-scope="all_subscribed"]') as HTMLButtonElement;
    const feedRow1 = container.querySelector('[data-feed-id="feed-1"]') as HTMLElement;

    act(() => {
      allRssBtn.click();
      feedRow1.click();
      allSubBtn.click();
    });

    expect(onSelectScope).toHaveBeenNthCalledWith(1, "all_rss");
    expect(onSelectScope).toHaveBeenNthCalledWith(2, "feed-1");
    expect(onSelectScope).toHaveBeenNthCalledWith(3, "all_subscribed");

    // Verify exact query contract for every scope
    expect(buildFeedArticleListQuery("all_subscribed")).toEqual({
      status: "all",
      onlySubscribedFeeds: true,
      excludeStress: true,
    });
    expect(buildFeedArticleListQuery("all_rss")).toEqual({
      status: "all",
      sourceType: "rss",
      excludeStress: true,
    });
    const concreteQuery = buildFeedArticleListQuery("feed-1");
    expect(concreteQuery).toEqual({
      status: "all",
      feedId: "feed-1",
      excludeStress: true,
    });
    expect(concreteQuery.sourceType).toBeUndefined();
  });

  it("handles single-feed refresh, refresh-all summary, and error reporting without triggering row selection", async () => {
    const onSelectScope = vi.fn();
    const onRefreshFeed = vi.fn(
      async (): Promise<FeedRefreshResult> => ({
        feedId: "feed-1",
        feedTitle: "技术周刊",
        addedCount: 0,
        linkedCount: 0,
        skippedCount: 0,
        notModified: false,
        mediaQueuedCount: 0,
        error: "HTTP 502 Bad Gateway",
      })
    );
    const onRefreshAllFeeds = vi.fn(
      async (): Promise<FeedRefreshResult[]> => [
        {
          feedId: "feed-1",
          feedTitle: "技术周刊",
          addedCount: 4,
          linkedCount: 1,
          skippedCount: 1,
          notModified: false,
          mediaQueuedCount: 2,
          error: null,
        },
        {
          feedId: "feed-2",
          feedTitle: "失效源",
          addedCount: 0,
          linkedCount: 0,
          skippedCount: 0,
          notModified: false,
          mediaQueuedCount: 0,
          error: "连接超时",
        },
      ]
    );

    renderPane({
      feeds: [
        makeFeed({ id: "feed-1", title: "技术周刊" }),
        makeFeed({ id: "feed-2", title: "失效源", lastError: "上次抓取超时" }),
      ],
      onSelectScope,
      onRefreshFeed,
      onRefreshAllFeeds,
    });

    // Inline error line from feed.lastError is visibly rendered
    expect(container.textContent).toContain("上次抓取超时");

    // Clicking single-feed refresh MUST stopPropagation and surface refresh error
    const singleRefreshBtn = container.querySelector(
      'button[aria-label="刷新 技术周刊"]'
    ) as HTMLButtonElement;
    await act(async () => {
      singleRefreshBtn.click();
      await Promise.resolve();
    });
    expect(onRefreshFeed).toHaveBeenCalledWith("feed-1");
    expect(onSelectScope).not.toHaveBeenCalled();
    expect(container.textContent).toContain("HTTP 502 Bad Gateway");

    // Clicking refresh-all summarizes added + error counts
    const refreshAllBtn = container.querySelector(
      'button[aria-label="刷新全部订阅源"]'
    ) as HTMLButtonElement;
    await act(async () => {
      refreshAllBtn.click();
      await Promise.resolve();
    });
    expect(onRefreshAllFeeds).toHaveBeenCalledTimes(1);
    expect(container.textContent).toContain("新增 4 篇，1 个源失败");
    expect(container.textContent).toContain("失效源: 连接超时");
  });

  it("edits feed settings inline, requires explicit unsubscribe confirmation preserving articles, and reports delete errors", async () => {
    const onUpdateFeed = vi.fn(async (_id, patch) => makeFeed(patch));
    const onDeleteFeed = vi
      .fn<(_id: string) => Promise<void>>()
      .mockRejectedValueOnce(new Error("SQLITE_BUSY"))
      .mockResolvedValueOnce(undefined);

    renderPane({
      feeds: [makeFeed({ id: "feed-1", title: "设计札记", fetchIntervalMin: 30 })],
      onUpdateFeed,
      onDeleteFeed,
    });

    // Open inline settings panel
    const configBtn = container.querySelector(
      'button[aria-label="设置 设计札记"]'
    ) as HTMLButtonElement;
    act(() => {
      configBtn.click();
    });

    const intervalInput = container.querySelector(
      '.feed-config-panel input[type="number"]'
    ) as HTMLInputElement;
    expect(intervalInput).not.toBeNull();
    act(() => {
      // Values above 1440 should be clamped to 1440
      setInputValue(intervalInput, "2000");
    });

    const saveBtn = Array.from(container.querySelectorAll(".feed-config-panel button")).find((b) =>
      b.textContent?.trim() === "保存"
    ) as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
      await Promise.resolve();
    });
    expect(onUpdateFeed).toHaveBeenCalledWith("feed-1", {
      title: "设计札记",
      folder: "技术",
      fetchIntervalMin: 1440,
      fetchFullText: false,
      enabled: true,
    });

    // Reopen config and click "退订" -> shows reassurance before deleting
    act(() => {
      configBtn.click();
    });
    const unsubBtn = Array.from(container.querySelectorAll(".feed-config-panel button")).find((b) =>
      b.textContent?.includes("退订")
    ) as HTMLButtonElement;
    act(() => {
      unsubBtn.click();
    });
    expect(onDeleteFeed).not.toHaveBeenCalled();
    expect(container.textContent).toContain("退订后将保留已保存的文章、高亮和批注");

    // 1st attempt fails -> surfaces clear error
    const confirmBtn = Array.from(container.querySelectorAll(".feed-config-panel button")).find(
      (b) => b.textContent?.includes("确认退订")
    ) as HTMLButtonElement;
    await act(async () => {
      confirmBtn.click();
      await Promise.resolve();
    });
    expect(onDeleteFeed).toHaveBeenCalledTimes(1);
    expect(container.textContent).toContain("退订失败：SQLITE_BUSY");

    // 2nd attempt succeeds -> displays retained-articles notice
    await act(async () => {
      confirmBtn.click();
      await Promise.resolve();
    });
    expect(onDeleteFeed).toHaveBeenCalledTimes(2);
    expect(container.textContent).toContain("已退订「设计札记」（已存文章与高亮已保留）");
  });

  it("imports OPML files with detailed feedback and exports OPML cleanly", async () => {
    const onImportOpml = vi.fn(
      async (_xmlContent: string): Promise<OpmlImportResult> => ({
        importedCount: 3,
        skippedDuplicateCount: 2,
        invalidCount: 1,
        errors: ["ftp://bad.example.com/rss: 不支持的协议"],
      })
    );
    const onExportOpml = vi.fn(async () => "<opml version=\"2.0\"><body /></opml>");

    renderPane({ onImportOpml, onExportOpml });

    const fileInput = container.querySelector('input[aria-label="选择 OPML 文件"]') as HTMLInputElement;
    const mockFile = {
      name: "subs.opml",
      size: 128,
      text: async () => `<opml version="2.0"><body><outline xmlUrl="https://a.example.com/rss" /></body></opml>`,
    } as unknown as File;

    Object.defineProperty(fileInput, "files", {
      configurable: true,
      value: [mockFile],
    });

    await act(async () => {
      fileInput.dispatchEvent(new Event("change", { bubbles: true }));
      await Promise.resolve();
    });

    expect(onImportOpml).toHaveBeenCalledTimes(1);
    expect(onImportOpml.mock.calls[0][0]).toContain("https://a.example.com/rss");
    expect(container.textContent).toContain("OPML 导入完成：新增 3 个，跳过重复 2 个，无效 1 个");
    expect(container.textContent).toContain("ftp://bad.example.com/rss: 不支持的协议");

    const exportBtn = container.querySelector('button[aria-label="导出 OPML"]') as HTMLButtonElement;
    await act(async () => {
      exportBtn.click();
      await Promise.resolve();
    });
    expect(onExportOpml).toHaveBeenCalledTimes(1);
    expect(container.textContent).toContain("已导出 1 个订阅源为 OPML");
  });

  it("WebMockPlatformAdapter supports feed filtering, pagination cursors, media reads, and unsubscribe retention", async () => {
    const addedA = await platform.addFeed({
      url: "https://mock-feed-a.example.com/rss.xml",
      folder: "测试",
    });
    const addedB = await platform.addFeed({
      url: "https://mock-feed-b.example.com/rss.xml",
    });
    expect(addedA.alreadySubscribed).toBe(false);
    expect(addedB.alreadySubscribed).toBe(false);

    // Filter by specific feedId
    const pageA = await platform.listArticles({
      status: "all",
      feedId: addedA.feed.id,
      excludeStress: true,
    });
    expect(pageA.items).toHaveLength(1);
    expect(pageA.items[0].sourceType).toBe("rss");

    // Pagination with limit=1 across subscribed feeds
    const subPage1 = await platform.listArticles({
      status: "all",
      onlySubscribedFeeds: true,
      limit: 1,
    });
    expect(subPage1.items).toHaveLength(1);
    expect(subPage1.totalCount).toBeGreaterThanOrEqual(2);
    expect(subPage1.nextCursor).not.toBeNull();

    const subPage2 = await platform.listArticles({
      status: "all",
      onlySubscribedFeeds: true,
      cursor: subPage1.nextCursor,
      limit: 1,
    });
    expect(subPage2.items).toHaveLength(1);
    expect(subPage2.items[0].id).not.toBe(subPage1.items[0].id);

    // getArticleMedia returns matching contentRevision
    const media = await platform.getArticleMedia(pageA.items[0].id);
    expect(media).not.toBeNull();
    expect(media?.contentRevision).toBe(1);

    // Unsubscribing deletes feed but preserves articles in all_rss
    const artAId = pageA.items[0].id;
    await platform.deleteFeed(addedA.feed.id);
    const retained = await platform.getArticle(artAId);
    expect(retained).not.toBeNull();

    const allRss = await platform.listArticles({
      status: "all",
      sourceType: "rss",
    });
    expect(allRss.items.some((a) => a.id === artAId)).toBe(true);

    // getRssStats reflects active subscribed count separately from all RSS count
    const stats = await platform.getRssStats();
    expect(stats.totalSubscribedArticles).toBe(1);
    expect(stats.totalRssArticles).toBeGreaterThanOrEqual(2);

    // Nested OPML folder import preserves folder metadata
    const nestedOpml = `<?xml version="1.0" encoding="UTF-8"?>
      <opml version="2.0">
        <body>
          <outline text="工程设计" title="工程设计">
            <outline type="rss" text="Nested Blog" xmlUrl="https://nested-mock.example.com/feed.xml" />
          </outline>
        </body>
      </opml>`;
    const importRes = await platform.importOpml(nestedOpml);
    expect(importRes.importedCount).toBe(1);
    const feedsAfterOpml = await platform.listFeeds();
    const nestedFeed = feedsAfterOpml.find((f) => f.url === "https://nested-mock.example.com/feed.xml");
    expect(nestedFeed?.folder).toBe("工程设计");

    // Duplicate clip preserves the original at revision 1 even before highlighting
    const clip1 = await platform.createClip({
      url: "https://clip-freeze.example.com/post",
      title: "剪存冻结测试",
      contentMarkdown: "初版正文内容",
    });
    expect(clip1.article.contentRevision).toBe(1);
    const clip2 = await platform.createClip({
      url: "https://clip-freeze.example.com/post",
      title: "剪存冻结测试",
      contentMarkdown: "二版更新正文内容",
    });
    expect(clip2.article.contentRevision).toBe(1);
    expect(clip2.preservedUserEdits).toBe(true);
    expect(clip2.article.contentMarkdown).toBe("初版正文内容");

    await platform.createHighlight({
      articleId: clip2.article.id,
      color: "amber",
      quote: "初版正文",
      prefix: "",
      suffix: "",
      paragraphIndex: 0,
      startOffset: 0,
      endOffset: 4,
      expectedContentRevision: 1,
    });
    const clip3 = await platform.createClip({
      url: "https://clip-freeze.example.com/post",
      title: "剪存冻结测试",
      contentMarkdown: "试图覆写的第三版正文",
    });
    expect(clip3.preservedUserEdits).toBe(true);
    expect(clip3.article.contentRevision).toBe(1);

    // P2-3: WebMockPlatformAdapter fetchArticleFullText rejects non-RSS & user-edited RSS articles, and refresh returns linkedCount
    const nonRssFull = await platform.fetchArticleFullText(clip2.article.id, 1);
    expect(nonRssFull.upgraded).toBe(false);
    expect(nonRssFull.reason).toContain("RSS");

    const rssArtB = (
      await platform.listArticles({ status: "all", feedId: addedB.feed.id })
    ).items[0];
    expect(rssArtB).toBeDefined();
    // A duplicate does not revoke the RSS upgrade path
    const clippedOverRss = await platform.createClip({
      url: rssArtB.originalUrl,
      title: rssArtB.title,
      contentMarkdown: "用户手动剪存的精简内容",
    });
    const afterClip = await platform.fetchArticleFullText(
      rssArtB.id,
      clippedOverRss.article.contentRevision
    );
    expect(clippedOverRss.article.sourceType).toBe("rss");
    expect(clippedOverRss.article.contentRevision).toBe(1);
    expect(afterClip.upgraded).toBe(true);

    const mockRefreshRes = await platform.refreshFeed(addedB.feed.id);
    expect(mockRefreshRes.linkedCount).toBe(0);

    // Cleanup mock fixtures
    await platform.deleteFeed(addedB.feed.id);
    if (nestedFeed) await platform.deleteFeed(nestedFeed.id);
    await platform.deleteArticle(clip2.article.id);
    await platform.deleteArticle(rssArtB.id);
  });

  it.each(["selection", "draft"])("App preserves an active %s across ARTICLE_MEDIA_READY and feed refresh", async (mode) => {
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = MockResizeObserver;
    const origGetRect = Range.prototype.getBoundingClientRect;
    const origRaf = window.requestAnimationFrame;
    Range.prototype.getBoundingClientRect = () =>
      ({
        left: 100,
        top: 120,
        right: 220,
        bottom: 140,
        width: 120,
        height: 20,
        x: 100,
        y: 120,
        toJSON: () => ({}),
      }) as DOMRect;
    window.requestAnimationFrame = (cb) => {
      cb(performance.now());
      return 1;
    };
    (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};

    const imgUrl = "https://example.com/app-inline.png";
    const art: ArticleDetail = {
      id: "art-app-1",
      canonicalUrl: "https://example.com/post-1",
      originalUrl: "https://example.com/post-1",
      title: "App 媒体就绪与 RSS 刷新集成验证",
      displayTitle: "App 媒体就绪与 RSS 刷新集成验证",
      author: "Kuu",
      siteName: "example.com",
      publishedAt: "2026-12-27",
      clippedAt: 2000,
      updatedAt: 2000,
      status: "inbox",
      sourceType: "rss",
      excerpt: "测试摘要",
      displayExcerpt: "测试摘要",
      wordCount: 40,
      readingTimeMin: 1,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 1,
      contentMarkdown: `前段文本 ![架构](${imgUrl}) 后段关键结论。`,
      contentHtml: "",
      contentRevision: 1,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    };
    const hl: HighlightItem = {
      id: "hl-app-1",
      articleId: "art-app-1",
      articleDisplayTitle: "媒体就绪",
      color: "amber",
      quote: "后段关键结论",
      prefix: "",
      suffix: "",
      paragraphIndex: 0,
      endParagraphIndex: 0,
      startOffset: 6,
      endOffset: 12,
      note: "已有批注",
      tags: [],
      createdAt: 1000,
      updatedAt: 1000,
    };
    const feed1 = makeFeed({ id: "feed-app-1", title: "Kuu 周报" });

    const listArticlesSpy = vi.spyOn(platform, "listArticles").mockResolvedValue({
      items: [art],
      nextCursor: null,
      nextOffset: null,
      totalCount: 1,
      elapsedMs: 1.0,
    });
    const getArticleSpy = vi.spyOn(platform, "getArticle").mockResolvedValue(art);
    const listHighlightsSpy = vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [hl],
      totalCount: 1,
      hasMore: false,
      elapsedMs: 1.0,
    });
    const listFeedsSpy = vi.spyOn(platform, "listFeeds").mockResolvedValue([feed1]);
    vi.spyOn(platform, "getRssStats").mockResolvedValue({
      totalSubscribedArticles: 1,
      totalRssArticles: 1,
    });
    vi.spyOn(platform, "getSettings").mockResolvedValue({ ...DEFAULT_READER_SETTINGS });
    vi.spyOn(platform, "getIngestStatus").mockResolvedValue({
      running: true,
      bindAddr: "http://127.0.0.1:24781",
      tokenPreview: "ok",
    });
    const getArticleMediaSpy = vi.spyOn(platform, "getArticleMedia").mockResolvedValue({
      articleId: "art-app-1",
      contentRevision: 1,
      leadImageHash: "d".repeat(64),
      mediaMap: {
        [imgUrl]: {
          sha256: "d".repeat(64),
          originalUrl: imgUrl,
          mimeType: "image/png",
          width: 640,
          height: 360,
          previewUrl: `kuu-media://localhost/preview/${"d".repeat(64)}`,
          originalLocalUrl: `kuu-media://localhost/original/${"d".repeat(64)}`,
          picgoUrl: null,
        },
      },
    });

    try {
      vi.useFakeTimers();

      act(() => {
        root.render(<App />);
      });
      // Let initial 0ms listArticles timer fire, select first article, load highlights, and flush margin-rail RAF
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20);
      });

      expect(getArticleSpy).toHaveBeenCalledTimes(1);
      expect(listHighlightsSpy).toHaveBeenCalledTimes(1);
      expect(container.querySelector(".kuu-img-placeholder")).not.toBeNull();

      if (mode === "selection") {
        const node = container.querySelector(".kuu-prose p")!.firstChild!;
        const range = document.createRange();
        range.setStart(node, 0);
        range.setEnd(node, 4);
        const selection = window.getSelection()!;
        selection.removeAllRanges();
        selection.addRange(range);
        await act(async () => {
          emitTauriEvent(KUU_EVENTS.ARTICLE_MEDIA_READY, { articleId: art.id });
        });
        expect(getArticleMediaSpy).toHaveBeenCalledOnce();
        expect(selection.toString()).toBe("前段文本");
        expect(selection.getRangeAt(0).startContainer).toBe(node);
        expect(selection.getRangeAt(0).endOffset).toBe(4);
        expect(container.querySelector(".kuu-img-placeholder")).not.toBeNull();
        act(() => {
          selection.removeAllRanges();
          document.dispatchEvent(new Event("selectionchange"));
        });
        expect(container.querySelector(".kuu-img-placeholder")).toBeNull();
        expect(container.querySelector(".kuu-prose img")?.getAttribute("src")).toBe(
          "kuu-media://localhost/preview/" + "d".repeat(64)
        );
        return;
      }

      // Open annotation modal and type unsaved draft
      const card = container.querySelector(".margin-card") as HTMLElement;
      expect(card).not.toBeNull();
      act(() => {
        card.click();
      });
      const textarea = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      const nativeSetter = Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value"
      )!.set!;
      act(() => {
        nativeSetter.call(textarea, "绝不被媒体就绪或后台刷新打断的草稿");
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });

      // 1. Emit ARTICLE_MEDIA_READY -> must call getArticleMedia, NOT reload getArticle/listHighlights, and keep draft
      await act(async () => {
        emitTauriEvent(KUU_EVENTS.ARTICLE_MEDIA_READY, { articleId: "art-app-1" });
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(getArticleMediaSpy).toHaveBeenCalledTimes(1);
      expect(getArticleMediaSpy).toHaveBeenCalledWith("art-app-1");
      expect(getArticleSpy).toHaveBeenCalledTimes(1);
      expect(listHighlightsSpy).toHaveBeenCalledTimes(1);
      expect(container.querySelector(".kuu-img-placeholder")).toBeNull();
      expect(container.querySelector("img.kuu-img")).not.toBeNull();
      expect(
        (container.querySelector(".modal-card textarea") as HTMLTextAreaElement)?.value
      ).toBe("绝不被媒体就绪或后台刷新打断的草稿");

      // 2. Emit 3 rapid FEED_REFRESHED events -> coalesced by 250ms debounce into 1 silent refresh, draft & selection intact
      const feedCallsBefore = listFeedsSpy.mock.calls.length;
      const listCallsBefore = listArticlesSpy.mock.calls.length;

      await act(async () => {
        emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
          feedId: "feed-app-1",
          addedCount: 1,
          linkedCount: 0,
          skippedCount: 0,
          notModified: false,
          error: null,
        });
        await vi.advanceTimersByTimeAsync(100);
        emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
          feedId: "feed-app-1",
          addedCount: 2,
          linkedCount: 0,
          skippedCount: 0,
          notModified: false,
          error: null,
        });
        await vi.advanceTimersByTimeAsync(100);
        emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
          feedId: "feed-app-1",
          addedCount: 0,
          linkedCount: 0,
          skippedCount: 0,
          notModified: true,
          error: null,
        });
        // Not yet 250ms after last event -> no refresh yet!
        expect(listFeedsSpy.mock.calls.length).toBe(feedCallsBefore);
        await vi.advanceTimersByTimeAsync(260);
      });

      expect(listFeedsSpy.mock.calls.length).toBe(feedCallsBefore + 1);
      expect(listArticlesSpy.mock.calls.length).toBe(listCallsBefore + 1);
      expect(
        (container.querySelector(".modal-card textarea") as HTMLTextAreaElement)?.value
      ).toBe("绝不被媒体就绪或后台刷新打断的草稿");
    } finally {
      window.requestAnimationFrame = origRaf;
      if (origGetRect) {
        Range.prototype.getBoundingClientRect = origGetRect;
      } else {
        delete (Range.prototype as unknown as { getBoundingClientRect?: unknown })
          .getBoundingClientRect;
      }
    }
  });

  it("displays deduplicated getRssStats counts instead of summing feed.articleCount and toggles collapsible pane (P2-1/P2-6)", () => {
    renderPane({
      feeds: [
        makeFeed({ id: "feed-a", title: "源 A", articleCount: 12 }),
        makeFeed({ id: "feed-b", title: "源 B", articleCount: 10 }),
      ],
      rssStats: {
        totalSubscribedArticles: 15,
        totalRssArticles: 21,
      },
      selectedScope: "feed-a",
    });

    // Must display deduplicated 15 from rssStats, NOT naive sum 22
    const subBadge = container.querySelector('[data-testid="subscribed-dedup-count"]');
    const allRssBadge = container.querySelector('[data-testid="all-rss-count"]');
    expect(subBadge?.textContent).toBe("15");
    expect(allRssBadge?.textContent).toBe("21");

    // Collapsing turns FeedsPane into single-row switcher showing active scope label
    const collapseBtn = container.querySelector(
      'button[aria-label="折叠订阅源列表"]'
    ) as HTMLButtonElement;
    expect(collapseBtn).not.toBeNull();
    act(() => {
      collapseBtn.click();
    });
    expect(container.querySelector(".feeds-pane.collapsed")).not.toBeNull();
    expect(container.querySelector(".feeds-scroll")).toBeNull();
    expect(container.querySelector(".feeds-header-title")?.textContent).toBe("源 A");

    // Expanding restores feed list
    const expandBtn = container.querySelector(
      'button[aria-label="展开订阅源列表"]'
    ) as HTMLButtonElement;
    act(() => {
      expandBtn.click();
    });
    expect(container.querySelector(".feeds-scroll")).not.toBeNull();
  });

  it("rejects OPML files larger than 2 MiB before calling file.text() (P2-5)", async () => {
    const onImportOpml = vi.fn();
    renderPane({ onImportOpml });

    const fileInput = container.querySelector(
      'input[aria-label="选择 OPML 文件"]'
    ) as HTMLInputElement;
    const textSpy = vi.fn(async () => "<opml />");
    const oversizedFile = {
      name: "huge.opml",
      size: 2 * 1024 * 1024 + 1,
      text: textSpy,
    } as unknown as File;

    Object.defineProperty(fileInput, "files", {
      configurable: true,
      value: [oversizedFile],
    });

    await act(async () => {
      fileInput.dispatchEvent(new Event("change", { bubbles: true }));
      await Promise.resolve();
    });

    expect(textSpy).not.toHaveBeenCalled();
    expect(onImportOpml).not.toHaveBeenCalled();
    expect(container.textContent).toContain("超过 2 MiB 上限");
  });

  it("App handles ARTICLE_CONTENT_UPDATED immediately when idle, defers while editing note draft, and skips list reload on 304 FEED_REFRESHED (P1-5/P2-2)", async () => {
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = MockResizeObserver;
    const origGetRect = Range.prototype.getBoundingClientRect;
    Range.prototype.getBoundingClientRect = () =>
      ({
        left: 100,
        top: 120,
        right: 220,
        bottom: 140,
        width: 120,
        height: 20,
        x: 100,
        y: 120,
        toJSON: () => ({}),
      }) as DOMRect;
    (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};

    let currentRev = 1;
    const makeVersionedArticle = (rev: number): ArticleDetail => ({
      id: "art-upgrade-1",
      canonicalUrl: "https://example.com/upgrade-1",
      originalUrl: "https://example.com/upgrade-1",
      title: "后台全文升级文章",
      displayTitle: "后台全文升级文章",
      author: "Kuu",
      siteName: "example.com",
      publishedAt: "2026-12-27",
      clippedAt: 2000,
      updatedAt: 2000 + rev,
      status: "inbox",
      sourceType: "rss",
      excerpt: "测试摘要",
      displayExcerpt: "测试摘要",
      wordCount: 50 * rev,
      readingTimeMin: 1,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 1,
      contentMarkdown: `第 ${rev} 版正文内容：包含关键批注锚点。`,
      contentHtml: "",
      contentRevision: rev,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    });
    const hl: HighlightItem = {
      id: "hl-upg-1",
      articleId: "art-upgrade-1",
      articleDisplayTitle: "后台全文升级文章",
      color: "amber",
      quote: "关键批注锚点",
      prefix: "",
      suffix: "",
      paragraphIndex: 0,
      endParagraphIndex: 0,
      startOffset: 10,
      endOffset: 16,
      note: "已有批注",
      tags: [],
      createdAt: 1000,
      updatedAt: 1000,
    };

    const listArticlesSpy = vi.spyOn(platform, "listArticles").mockResolvedValue({
      items: [makeVersionedArticle(1)],
      nextCursor: null,
      nextOffset: null,
      totalCount: 1,
      elapsedMs: 1.0,
    });
    const getArticleSpy = vi
      .spyOn(platform, "getArticle")
      .mockImplementation(async () => makeVersionedArticle(currentRev));
    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [hl],
      totalCount: 1,
      hasMore: false,
      elapsedMs: 1.0,
    });
    const listFeedsSpy = vi.spyOn(platform, "listFeeds").mockResolvedValue([makeFeed()]);
    const getRssStatsSpy = vi.spyOn(platform, "getRssStats").mockResolvedValue({
      totalSubscribedArticles: 7,
      totalRssArticles: 9,
    });
    vi.spyOn(platform, "getSettings").mockResolvedValue({ ...DEFAULT_READER_SETTINGS });
    vi.spyOn(platform, "getIngestStatus").mockResolvedValue({
      running: true,
      bindAddr: "http://127.0.0.1:24781",
      tokenPreview: "ok",
    });

    try {
      vi.useFakeTimers();

      act(() => {
        root.render(<App />);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20);
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20);
      });

      expect(getArticleSpy).toHaveBeenCalledTimes(1);
      expect(container.textContent).toContain("第 1 版正文内容");

      // 1. Background image-less full-text upgrade (rev 1 -> 2) while NO note editor is open -> auto-reloads immediately!
      currentRev = 2;
      await act(async () => {
        emitTauriEvent(KUU_EVENTS.ARTICLE_CONTENT_UPDATED, {
          articleId: "art-upgrade-1",
          contentRevision: 2,
        });
        await Promise.resolve();
        await Promise.resolve();
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20);
      });

      expect(getArticleSpy).toHaveBeenCalledTimes(2);
      expect(container.textContent).toContain("第 2 版正文内容");

      // 2. Open annotation modal and type unsaved draft, then receive rev 2 -> 3 -> MUST defer reload and preserve draft!
      const card = container.querySelector(".margin-card") as HTMLElement;
      expect(card).not.toBeNull();
      act(() => {
        card.click();
      });
      const textarea = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      const nativeSetter = Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value"
      )!.set!;
      act(() => {
        nativeSetter.call(textarea, "升级期间正在编辑的草稿");
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });

      currentRev = 3;
      await act(async () => {
        emitTauriEvent(KUU_EVENTS.ARTICLE_CONTENT_UPDATED, {
          articleId: "art-upgrade-1",
          contentRevision: 3,
        });
        await Promise.resolve();
      });

      // Still at 2 calls, modal still open with draft intact
      expect(getArticleSpy).toHaveBeenCalledTimes(2);
      expect(
        (container.querySelector(".modal-card textarea") as HTMLTextAreaElement)?.value
      ).toBe("升级期间正在编辑的草稿");

      // Closing annotation modal triggers the deferred reload cleanly -> catches up to rev 3!
      const cancelBtn = Array.from(container.querySelectorAll(".modal-card button")).find(
        (b) => b.textContent?.trim() === "取消"
      ) as HTMLButtonElement;
      await act(async () => {
        cancelBtn.click();
        await Promise.resolve();
        await Promise.resolve();
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(20);
      });

      expect(getArticleSpy).toHaveBeenCalledTimes(3);
      expect(container.textContent).toContain("第 3 版正文内容");

      // 3. 304 / addedCount === 0 FEED_REFRESHED updates feeds & rssStats but MUST NOT reload article list!
      const feedsCallsBefore304 = listFeedsSpy.mock.calls.length;
      const statsCallsBefore304 = getRssStatsSpy.mock.calls.length;
      const listCallsBefore304 = listArticlesSpy.mock.calls.length;

      await act(async () => {
        emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
          feedId: "feed-1",
          addedCount: 0,
          linkedCount: 0,
          skippedCount: 10,
          notModified: true,
          error: null,
        });
        await vi.advanceTimersByTimeAsync(300);
      });

      expect(listFeedsSpy.mock.calls.length).toBe(feedsCallsBefore304 + 1);
      expect(getRssStatsSpy.mock.calls.length).toBe(statsCallsBefore304 + 1);
      expect(listArticlesSpy.mock.calls.length).toBe(listCallsBefore304);

      // 4. Switching to "订阅" renders 3-column stacked middle column with FeedsPane + embedded ArticleList + deduplicated count
      const feedsNavBtn = Array.from(container.querySelectorAll(".sidebar .nav-item")).find((b) =>
        b.textContent?.includes("订阅")
      ) as HTMLButtonElement;
      await act(async () => {
        feedsNavBtn.click();
        await vi.advanceTimersByTimeAsync(20);
      });
      expect(container.querySelector(".middle-column-stacked")).not.toBeNull();
      expect(container.querySelector(".middle-column-stacked .feeds-pane")).not.toBeNull();
      expect(container.querySelector(".middle-column-stacked .list-pane.embedded")).not.toBeNull();
      expect(container.querySelector('[data-testid="subscribed-dedup-count"]')?.textContent).toBe("7");
    } finally {
      if (origGetRect) {
        Range.prototype.getBoundingClientRect = origGetRect;
      } else {
        delete (Range.prototype as unknown as { getBoundingClientRect?: unknown })
          .getBoundingClientRect;
      }
    }
  });

  it("App discards stale rev 1 snapshot when ARTICLE_CONTENT_UPDATED rev 2 arrives during in-flight initial load (P1-4)", async () => {
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = MockResizeObserver;
    (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};

    const makeArt = (rev: number, body: string): ArticleDetail => ({
      id: "art-race-1",
      canonicalUrl: "https://example.com/race-1",
      originalUrl: "https://example.com/race-1",
      title: "首次加载竞态文章",
      displayTitle: "首次加载竞态文章",
      author: "Kuu",
      siteName: "example.com",
      publishedAt: "2026-12-27",
      clippedAt: 3000,
      updatedAt: 3000 + rev,
      status: "inbox",
      sourceType: "rss",
      excerpt: "摘要",
      displayExcerpt: "摘要",
      wordCount: 50 * rev,
      readingTimeMin: 1,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 0,
      contentMarkdown: body,
      contentHtml: "",
      contentRevision: rev,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    });

    vi.spyOn(platform, "listArticles").mockResolvedValue({
      items: [makeArt(1, "旧版摘要 Rev1")],
      nextCursor: null,
      nextOffset: null,
      totalCount: 1,
      elapsedMs: 1.0,
    });
    const getArticleSpy = vi
      .spyOn(platform, "getArticle")
      .mockResolvedValueOnce(makeArt(1, "旧版摘要 Rev1"))
      .mockResolvedValueOnce(makeArt(2, "新版全文 Rev2 已自动追齐"));

    let resolveFirstHighlights!: () => void;
    const listHighlightsSpy = vi
      .spyOn(platform, "listHighlights")
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveFirstHighlights = () =>
              resolve({ items: [], totalCount: 0, hasMore: false, elapsedMs: 1.0 });
          })
      )
      .mockResolvedValue({ items: [], totalCount: 0, hasMore: false, elapsedMs: 1.0 });

    vi.spyOn(platform, "listFeeds").mockResolvedValue([]);
    vi.spyOn(platform, "getRssStats").mockResolvedValue({
      totalSubscribedArticles: 0,
      totalRssArticles: 1,
    });
    vi.spyOn(platform, "getSettings").mockResolvedValue({ ...DEFAULT_READER_SETTINGS });
    vi.spyOn(platform, "getIngestStatus").mockResolvedValue({
      running: true,
      bindAddr: "http://127.0.0.1:24781",
      tokenPreview: "ok",
    });

    vi.useFakeTimers();
    act(() => {
      root.render(<App />);
    });
    // Flush initial listArticles + first getArticle (listHighlights is now pending!)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20);
    });

    expect(getArticleSpy).toHaveBeenCalledTimes(1);
    expect(listHighlightsSpy).toHaveBeenCalledTimes(1);
    // Reader has NOT mounted yet
    expect(container.textContent).not.toContain("旧版摘要 Rev1");

    // Emit image-less ARTICLE_CONTENT_UPDATED rev 2 while initial load is still in flight!
    act(() => {
      emitTauriEvent(KUU_EVENTS.ARTICLE_CONTENT_UPDATED, {
        articleId: "art-race-1",
        contentRevision: 2,
      });
    });

    // Release pending listHighlights for rev 1 -> App MUST discard rev 1 and reload rev 2!
    await act(async () => {
      resolveFirstHighlights();
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
      await vi.advanceTimersByTimeAsync(20);
    });

    expect(getArticleSpy).toHaveBeenCalledTimes(2);
    expect(container.textContent).toContain("新版全文 Rev2 已自动追齐");
    expect(container.textContent).not.toContain("旧版摘要 Rev1");
  });

  it("App refreshes feeds list on linkedCount > 0 while still skipping pure 304 (P1-6)", async () => {
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = MockResizeObserver;
    (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};

    const initialArt: ArticleDetail = {
      id: "art-existing-1",
      canonicalUrl: "https://example.com/e1",
      originalUrl: "https://example.com/e1",
      title: "原有订阅文章",
      displayTitle: "原有订阅文章",
      author: "Kuu",
      siteName: "example.com",
      publishedAt: "2026-12-27",
      clippedAt: 2000,
      updatedAt: 2000,
      status: "inbox",
      sourceType: "rss",
      excerpt: "摘要一",
      displayExcerpt: "摘要一",
      wordCount: 30,
      readingTimeMin: 1,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 0,
      contentMarkdown: "原有正文",
      contentHtml: "",
      contentRevision: 1,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    };
    const linkedArt: ArticleDetail = {
      ...initialArt,
      id: "art-linked-2",
      canonicalUrl: "https://example.com/clipped-2",
      originalUrl: "https://example.com/clipped-2",
      title: "已剪存并新关联到该源的文章",
      displayTitle: "已剪存并新关联到该源的文章",
      sourceType: "clip",
      clippedAt: 2500,
    };

    let currentItems: ArticleDetail[] = [initialArt];
    const listArticlesSpy = vi.spyOn(platform, "listArticles").mockImplementation(async () => ({
      items: currentItems,
      nextCursor: null,
      nextOffset: null,
      totalCount: currentItems.length,
      elapsedMs: 1.0,
    }));
    vi.spyOn(platform, "getArticle").mockResolvedValue(initialArt);
    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [],
      totalCount: 0,
      hasMore: false,
      elapsedMs: 1.0,
    });
    vi.spyOn(platform, "listFeeds").mockResolvedValue([makeFeed({ id: "feed-1", title: "技术周刊" })]);
    vi.spyOn(platform, "getRssStats").mockResolvedValue({
      totalSubscribedArticles: 2,
      totalRssArticles: 1,
    });
    vi.spyOn(platform, "getSettings").mockResolvedValue({ ...DEFAULT_READER_SETTINGS });
    vi.spyOn(platform, "getIngestStatus").mockResolvedValue({
      running: true,
      bindAddr: "http://127.0.0.1:24781",
      tokenPreview: "ok",
    });

    vi.useFakeTimers();
    act(() => {
      root.render(<App />);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20);
    });

    // Switch to "订阅" view
    const feedsNavBtn = Array.from(container.querySelectorAll(".sidebar .nav-item")).find((b) =>
      b.textContent?.includes("订阅")
    ) as HTMLButtonElement;
    await act(async () => {
      feedsNavBtn.click();
      await vi.advanceTimersByTimeAsync(20);
    });

    const callsBefore304 = listArticlesSpy.mock.calls.length;

    // 1. Pure 304 (addedCount: 0, linkedCount: 0) -> MUST NOT refresh article list
    await act(async () => {
      emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
        feedId: "feed-1",
        addedCount: 0,
        linkedCount: 0,
        skippedCount: 5,
        notModified: true,
        error: null,
      });
      await vi.advanceTimersByTimeAsync(300);
    });
    expect(listArticlesSpy.mock.calls.length).toBe(callsBefore304);

    // 2. Existing clipped article newly linked to feed (addedCount: 0, linkedCount: 1) -> MUST refresh list!
    currentItems = [linkedArt, initialArt];
    await act(async () => {
      emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
        feedId: "feed-1",
        addedCount: 0,
        linkedCount: 1,
        skippedCount: 0,
        notModified: false,
        error: null,
      });
      await vi.advanceTimersByTimeAsync(300);
    });
    expect(listArticlesSpy.mock.calls.length).toBe(callsBefore304 + 1);
    expect(container.textContent).toContain("共 2 篇");
  });

  it("App preserves >200 loaded articles across <=200 page batches during refresh without truncating (P2-1)", async () => {
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = MockResizeObserver;
    (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};

    const all250: ArticleDetail[] = Array.from({ length: 250 }, (_, i) => ({
      id: `art-pg-${String(i).padStart(3, "0")}`,
      canonicalUrl: `https://example.com/pg/${i}`,
      originalUrl: `https://example.com/pg/${i}`,
      title: `分页文章 ${i}`,
      displayTitle: `分页文章 ${i}`,
      author: "Kuu",
      siteName: "example.com",
      publishedAt: "2026-12-27",
      clippedAt: 10000 - i,
      updatedAt: 10000 - i,
      status: "inbox",
      sourceType: "rss",
      excerpt: `摘要 ${i}`,
      displayExcerpt: `摘要 ${i}`,
      wordCount: 30,
      readingTimeMin: 1,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 0,
      contentMarkdown: `正文 ${i}`,
      contentHtml: "",
      contentRevision: 1,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    }));

    let initialCall = true;
    const listArticlesSpy = vi.spyOn(platform, "listArticles").mockImplementation(async (q) => {
      // Initial mount seeds 240 already-loaded articles; subsequent refresh calls simulate Rust's 200-item hard cap
      if (initialCall) {
        initialCall = false;
        return {
          items: all250.slice(0, 240),
          nextCursor: { clippedAt: all250[239].clippedAt, id: all250[239].id },
          nextOffset: null,
          totalCount: 250,
          elapsedMs: 1.0,
        };
      }
      const cappedLimit = Math.min(200, q.limit ?? 80);
      let startIdx = 0;
      if (q.cursor) {
        const cursorIdx = all250.findIndex((a) => a.id === q.cursor!.id);
        startIdx = cursorIdx >= 0 ? cursorIdx + 1 : all250.length;
      }
      const slice = all250.slice(startIdx, startIdx + cappedLimit);
      const last = slice[slice.length - 1];
      const hasMore = startIdx + slice.length < all250.length;
      return {
        items: slice,
        nextCursor: hasMore && last ? { clippedAt: last.clippedAt, id: last.id } : null,
        nextOffset: null,
        totalCount: all250.length,
        elapsedMs: 1.0,
      };
    });
    vi.spyOn(platform, "getArticle").mockResolvedValue(all250[0]);
    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [],
      totalCount: 0,
      hasMore: false,
      elapsedMs: 1.0,
    });
    vi.spyOn(platform, "listFeeds").mockResolvedValue([makeFeed({ id: "feed-1" })]);
    vi.spyOn(platform, "getRssStats").mockResolvedValue({
      totalSubscribedArticles: 250,
      totalRssArticles: 250,
    });
    vi.spyOn(platform, "getSettings").mockResolvedValue({ ...DEFAULT_READER_SETTINGS });
    vi.spyOn(platform, "getIngestStatus").mockResolvedValue({
      running: true,
      bindAddr: "http://127.0.0.1:24781",
      tokenPreview: "ok",
    });

    vi.useFakeTimers();
    act(() => {
      root.render(<App />);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20);
    });
    expect(listArticlesSpy).toHaveBeenCalledTimes(1);

    // Emit FEED_REFRESHED with addedCount: 1 while 240 articles are loaded -> must batch in <=200 pages (200 + 40)
    await act(async () => {
      emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
        feedId: "feed-1",
        addedCount: 1,
        linkedCount: 0,
        skippedCount: 0,
        notModified: false,
        error: null,
      });
      await vi.advanceTimersByTimeAsync(300);
    });

    // Call 0 = initial seed; Call 1 = page 1 (limit 200, cursor null); Call 2 = page 2 (limit 40, cursor = item 199)
    expect(listArticlesSpy).toHaveBeenCalledTimes(3);
    const refreshCall1 = listArticlesSpy.mock.calls[1][0];
    const refreshCall2 = listArticlesSpy.mock.calls[2][0];
    expect(refreshCall1.limit).toBe(200);
    expect(refreshCall1.cursor).toBeNull();
    expect(refreshCall2.limit).toBe(40);
    expect(refreshCall2.cursor).toEqual({
      clippedAt: all250[199].clippedAt,
      id: all250[199].id,
    });
  });

  it("App preserves all 1,040 loaded articles across 6 <=200 page batches on FEED_REFRESHED without 1,000-item truncation (P2-1)", async () => {
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = MockResizeObserver;
    (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};

    const total = 1040;
    const all1040: ArticleDetail[] = Array.from({ length: total }, (_, i) => ({
      id: `art-k-${String(i).padStart(4, "0")}`,
      canonicalUrl: `https://example.com/k/${i}`,
      originalUrl: `https://example.com/k/${i}`,
      title: `超长分页文章 ${i}`,
      displayTitle: `超长分页文章 ${i}`,
      author: "Kuu",
      siteName: "example.com",
      publishedAt: "2026-12-27",
      clippedAt: 20000 - i,
      updatedAt: 20000 - i,
      status: "inbox",
      sourceType: "rss",
      excerpt: `摘要 ${i}`,
      displayExcerpt: `摘要 ${i}`,
      wordCount: 30,
      readingTimeMin: 1,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 0,
      contentMarkdown: `正文 ${i}`,
      contentHtml: "",
      contentRevision: 1,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    }));

    let initialCall = true;
    const listArticlesSpy = vi.spyOn(platform, "listArticles").mockImplementation(async (q) => {
      if (initialCall) {
        initialCall = false;
        return {
          items: all1040.slice(0, 1040),
          nextCursor: null,
          nextOffset: null,
          totalCount: 1040,
          elapsedMs: 1.0,
        };
      }
      const cappedLimit = Math.min(200, q.limit ?? 80);
      let startIdx = 0;
      if (q.cursor) {
        const cursorIdx = all1040.findIndex((a) => a.id === q.cursor!.id);
        startIdx = cursorIdx >= 0 ? cursorIdx + 1 : all1040.length;
      }
      const slice = all1040.slice(startIdx, startIdx + cappedLimit);
      const last = slice[slice.length - 1];
      const hasMore = startIdx + slice.length < all1040.length;
      return {
        items: slice,
        nextCursor: hasMore && last ? { clippedAt: last.clippedAt, id: last.id } : null,
        nextOffset: null,
        totalCount: all1040.length,
        elapsedMs: 1.0,
      };
    });
    vi.spyOn(platform, "getArticle").mockResolvedValue(all1040[0]);
    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [],
      totalCount: 0,
      hasMore: false,
      elapsedMs: 1.0,
    });
    vi.spyOn(platform, "listFeeds").mockResolvedValue([makeFeed({ id: "feed-1" })]);
    vi.spyOn(platform, "getRssStats").mockResolvedValue({
      totalSubscribedArticles: 1040,
      totalRssArticles: 1040,
    });
    vi.spyOn(platform, "getSettings").mockResolvedValue({ ...DEFAULT_READER_SETTINGS });
    vi.spyOn(platform, "getIngestStatus").mockResolvedValue({
      running: true,
      bindAddr: "http://127.0.0.1:24781",
      tokenPreview: "ok",
    });

    vi.useFakeTimers();
    act(() => {
      root.render(<App />);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20);
    });
    expect(listArticlesSpy).toHaveBeenCalledTimes(1);

    // Emit FEED_REFRESHED while 1,040 items are loaded -> MUST fetch 6 batches (200*5 + 40) with ZERO 1,000-item truncation
    await act(async () => {
      emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
        feedId: "feed-1",
        addedCount: 1,
        linkedCount: 0,
        skippedCount: 0,
        notModified: false,
        error: null,
      });
      await vi.advanceTimersByTimeAsync(300);
    });

    const refreshCalls = listArticlesSpy.mock.calls.slice(1).map((c) => c[0]);
    expect(refreshCalls).toHaveLength(6);
    expect(refreshCalls.map((c) => c.limit)).toEqual([200, 200, 200, 200, 200, 40]);
    for (const c of refreshCalls) {
      expect(c.limit).toBeLessThanOrEqual(200);
    }

    // Trigger a second refresh to verify articlesRef.current.length stayed 1,040 (NOT truncated to 1,000!)
    await act(async () => {
      emitTauriEvent(KUU_EVENTS.FEED_REFRESHED, {
        feedId: "feed-1",
        addedCount: 1,
        linkedCount: 0,
        skippedCount: 0,
        notModified: false,
        error: null,
      });
      await vi.advanceTimersByTimeAsync(300);
    });
    const secondRefreshCalls = listArticlesSpy.mock.calls.slice(7).map((c) => c[0]);
    expect(secondRefreshCalls).toHaveLength(6);
    expect(secondRefreshCalls.map((c) => c.limit)).toEqual([200, 200, 200, 200, 200, 40]);
  });

  it("WebMockPlatformAdapter aligns userEdited title protection and Rust visible-text char+word growth thresholds (P2-2)", async () => {
    // 1. Title update marks article userEdited -> freezes BOTH normal re-clip AND RSS full-text fetch!
    const feedRes = await platform.addFeed({
      url: "https://title-guard-mock.example.com/rss.xml",
    });
    const rssArt = (
      await platform.listArticles({ status: "all", feedId: feedRes.feed.id })
    ).items[0];
    expect(rssArt).toBeDefined();

    await platform.updateArticle(rssArt.id, { title: "用户手动修改后的标题" });

    // Normal duplicate re-clip (forceOverwrite !== true) MUST freeze content & preserve user edits
    const reclipped = await platform.createClip({
      url: rssArt.originalUrl,
      title: "外部重新剪存的标题",
      contentMarkdown: "试图覆盖用户已编辑文章的新正文",
    });
    expect(reclipped.deduplicated).toBe(true);
    expect(reclipped.preservedUserEdits).toBe(true);
    expect(reclipped.article.title).toBe("用户手动修改后的标题");
    expect(reclipped.article.contentRevision).toBe(1);

    // RSS full-text fetch MUST also reject user-edited article
    const blockedFullText = await platform.fetchArticleFullText(rssArt.id, 1);
    expect(blockedFullText.upgraded).toBe(false);
    expect(blockedFullText.reason).toContain("手动编辑");

    // 2. Visible-text stripper & joint char+word growth gate mirror Rust db.rs exactly
    const baseMd = "这是一段原始正文摘要，包含核心技术背景说明与关键架构原则，用来验证全文抓取防降级门槛。";
    // Pure image / link-stuffed boilerplate with huge URLs MUST be rejected
    const pureImagePayload = `![封面](<https://cdn.example.com/${"a".repeat(500)}.png>)`;
    expect(stripMarkdownToVisibleText(pureImagePayload).trim()).toBe("");
    expect(isSignificantlyRicherContent(baseMd, pureImagePayload)).toBe(false);

    const linkStuffedPayload = `[摘要](https://cdn.example.com/${"b".repeat(500)})`;
    expect(isSignificantlyRicherContent(baseMd, linkStuffedPayload)).toBe(false);

    // Shortened or trivially padded (<20 words & <80 chars) payload MUST be rejected
    expect(isSignificantlyRicherContent(baseMd, "更短的正文")).toBe(false);
    expect(isSignificantlyRicherContent(baseMd, `${baseMd}补充十个字而已。`)).toBe(false);

    // Dual-end punctuation counterexample: "摘要" (2 words) -> "摘要" + "甲，乙。".repeat(6) (14 words, 26 visible chars)
    // Chinese punctuation MUST NOT inflate word count; both isSignificantlyRicherContent and WebMock fetchArticleFullText MUST reject
    const punctOld = "摘要";
    const punctNew = `摘要${"甲，乙。".repeat(6)}`;
    expect(estimateReadingStats(punctOld).wordCount).toBe(2);
    expect(estimateReadingStats(punctNew).wordCount).toBe(14);
    expect(isSignificantlyRicherContent(punctOld, punctNew)).toBe(false);

    const punctMock = createWebMockPlatformAdapter({
      sampleFeedMarkdown: punctOld,
      synthesizeFullText: () => punctNew,
    });
    const punctFeed = await punctMock.addFeed({ url: "https://punct-counterexample.example.com/rss" });
    const [punct] = (await punctMock.listArticles({ status: "all", feedId: punctFeed.feed.id })).items;
    const punctUpgradeRes = await punctMock.fetchArticleFullText(punct.id, 1);
    expect(punctUpgradeRes.upgraded).toBe(false);
    expect(punctUpgradeRes.reason).toContain("未比现有正文更完整");
    expect(punctUpgradeRes.article.contentRevision).toBe(1);

    // Genuinely richer content (+>20 words & >=1.2x, or +>80 chars & >=1.2x) MUST pass
    const genuinelyRicher = `${baseMd}\n\n这里展开了完整的技术架构分析、并发锁协议设计与持久化待补图队列实现细节，从本地优先存储、零文本节点占位符到端到端数据一致性逐层阐述，提供充足且高质量的可见正文内容。`;
    expect(isSignificantlyRicherContent(baseMd, genuinelyRicher)).toBe(true);

    // Already-long RSS article (e.g. 600 visible chars) MUST reject mock's small append via 1.2x gate
    const longFeedRes = await platform.addFeed({
      url: "https://already-full-mock.example.com/rss.xml",
    });
    const longArt = (
      await platform.listArticles({ status: "all", feedId: longFeedRes.feed.id })
    ).items[0];
    const longMock = createWebMockPlatformAdapter({ sampleFeedMarkdown: "完整长文正文内容段落说明架构设计与实现细节。".repeat(35) });
    const longFeed = await longMock.addFeed({ url: "https://long.example.com/rss" });
    const [longRss] = (await longMock.listArticles({ status: "all", feedId: longFeed.feed.id })).items;
    const rejectedFull = await longMock.fetchArticleFullText(longRss.id, 1);
    expect(rejectedFull.upgraded).toBe(false);
    expect(rejectedFull.reason).toContain("未比现有正文更完整");

    // Cleanup mock fixtures
    await platform.deleteFeed(feedRes.feed.id);
    await platform.deleteFeed(longFeedRes.feed.id);
    await platform.deleteArticle(rssArt.id);
    await platform.deleteArticle(longArt.id);
  });

  it.each(["manual", "background"])("App preserves selection and rev-1 metadata when the %s update event precedes the response", async (mode) => {
    const manual = mode === "manual";
    const artV1: ArticleDetail = {
      id: "art-p1b-race",
      canonicalUrl: "https://example.com/p1b-race",
      originalUrl: "https://example.com/p1b-race",
      title: "异步划词保护测试",
      displayTitle: "异步划词保护测试",
      author: "Kuu",
      siteName: "example.com",
      publishedAt: "2026-12-27",
      clippedAt: 2000,
      updatedAt: 2000,
      status: "inbox",
      sourceType: "rss",
      excerpt: "版本一摘要文本",
      displayExcerpt: "版本一摘要文本",
      wordCount: 300,
      readingTimeMin: 2,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 0,
      contentMarkdown: "版本一原始正文段落用于测试在途自动重载不打断划词选区。".repeat(manual ? 24 : 12),
      contentHtml: "",
      contentRevision: 1,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    };
    const artV2: ArticleDetail = {
      ...artV1,
      contentRevision: 2,
      excerpt: "版本二全文摘要",
      displayExcerpt: "版本二全文摘要",
      displayTitle: "升级后的展示标题",
      leadImageHash: "cover-v2",
      contentMarkdown: "版本二全新完整正文内容，不应强行打断用户正在进行的划词选区。",
      updatedAt: 3000,
    };

    let resolveReloadV2!: (art: ArticleDetail | null) => void;
    let getArticleCall = 0;

    const origListArticles = platform.listArticles.bind(platform);
    const origGetArticle = platform.getArticle.bind(platform);
    const origListHighlights = platform.listHighlights.bind(platform);
    const origUpdateArticle = platform.updateArticle.bind(platform);
    const origListFeeds = platform.listFeeds.bind(platform);
    const origGetRssStats = platform.getRssStats.bind(platform);
    const origRangeRect = Range.prototype.getBoundingClientRect;
    const origRaf = globalThis.requestAnimationFrame;
    const origCancelRaf = globalThis.cancelAnimationFrame;
    const prevTauriInternals = (window as unknown as { __TAURI_INTERNALS__?: unknown })
      .__TAURI_INTERNALS__;
    (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ = {};

    globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
      cb(0);
      return 1;
    }) as typeof requestAnimationFrame;
    globalThis.cancelAnimationFrame = (() => {}) as typeof cancelAnimationFrame;
    Range.prototype.getBoundingClientRect = () =>
      ({
        left: 100,
        top: 120,
        right: 220,
        bottom: 140,
        width: 120,
        height: 20,
        x: 100,
        y: 120,
        toJSON: () => ({}),
      }) as DOMRect;

    vi.spyOn(platform, "listFeeds").mockResolvedValue([]);
    vi.spyOn(platform, "getRssStats").mockResolvedValue({
      totalSubscribedArticles: 0,
      totalRssArticles: 1,
    });
    const row = (item: ArticleSummary) =>
      [item.displayTitle, item.displayExcerpt, item.leadImageHash, item.contentRevision].join("|");
    vi.spyOn(articleList, "ArticleList").mockImplementation(({ items }) =>
      <div data-list="current">{items.map(row)}</div>);
    const visibleRow = () => container.querySelector("[data-list]")?.textContent;
    const list = vi.spyOn(platform, "listArticles").mockResolvedValue({
      items: [artV1],
      nextCursor: null,
      nextOffset: null,
      totalCount: 1,
      elapsedMs: 1,
    });
    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [],
      totalCount: 0,
      hasMore: false,
      elapsedMs: 1,
    });
    vi.spyOn(platform, "getArticle").mockImplementation(async (id: string) => {
      if (id !== artV1.id) return null;
      getArticleCall += 1;
      if (getArticleCall === 1) return artV1;
      if (!manual && getArticleCall === 2) {
        return new Promise<ArticleDetail | null>((resolve) => {
          resolveReloadV2 = resolve;
        });
      }
      return artV2;
    });
    vi.spyOn(platform, "updateArticle").mockImplementation(async (_id, patch) => ({
      ...artV2,
      isStarred: patch.isStarred ?? artV2.isStarred,
    }));

    let finishManual!: () => void;
    const fetchManual = vi.spyOn(platform, "fetchArticleFullText").mockImplementation(
      () => new Promise((resolve) => {
        finishManual = () => resolve({ article: artV2, upgraded: true, reason: null, mediaQueuedCount: 0 });
      })
    );
    try {
      // Mount first, then flush the list effect's zero-delay timer.
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      act(() => root.render(<App />));
      await act(async () => { await vi.advanceTimersByTimeAsync(0); });
      expect(container.textContent).toContain("版本一原始正文段落");

      const announce = () => emitTauriEvent(KUU_EVENTS.ARTICLE_CONTENT_UPDATED, {
        articleId: artV1.id, contentRevision: 2,
      });
      if (manual) {
        act(() => container.querySelector<HTMLButtonElement>('[title="尝试从原文网页抓取完整正文"]')!.click());
        expect(fetchManual).toHaveBeenCalledWith(artV1.id, 1);
      } else {
        act(announce);
        expect(getArticleCall).toBe(2);
      }

      const p = container.querySelector('.kuu-prose [data-p-idx="0"]')!;
      const textNode = p.firstChild as Text;
      const range = document.createRange();
      range.setStart(textNode, 0);
      range.setEnd(textNode, 8);
      const sel = window.getSelection()!;
      sel.removeAllRanges();
      sel.addRange(range);
      act(() => {
        p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
      });
      expect(container.querySelector(".selection-popover")).not.toBeNull();

      if (manual) {
        act(announce);
        expect(container.textContent).toContain("完整正文已就绪");
      }
      await act(async () => {
        if (manual) finishManual();
        else resolveReloadV2(artV2);
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(container.textContent).toContain("版本一原始正文段落");
      expect(container.textContent).not.toContain("版本二全新完整正文内容");
      expect(container.querySelector(".article-title")?.textContent).toBe(artV1.displayTitle);
      expect(container.querySelector(".selection-popover")).not.toBeNull();
      expect(container.textContent).toContain("完整正文已就绪");

      expect(sel.getRangeAt(0).startContainer).toBe(textNode);
      expect(sel.getRangeAt(0).endOffset).toBe(8);
      expect(visibleRow()).toBe(row(artV1));
      const selected = textNode.data.slice(0, 8);
      list.mockResolvedValue({ items: [artV2], totalCount: 1, elapsedMs: 1, nextOffset: null, nextCursor: null });
      await act(async () => {
        emitTauriEvent(KUU_EVENTS.ARTICLE_CLIPPED, { articleId: artV1.id });
      });
      expect(getArticleCall).toBe(manual ? 1 : 2);
      expect(visibleRow()).toBe(row(artV1));
      expect(sel.toString()).toBe(selected);

      // Clicking star while rev-2 is pending MUST update ONLY star metadata, keeping rev-1正文!
      const starBtn = container.querySelector('button[title="星标"]') as HTMLButtonElement;
      expect(starBtn).not.toBeNull();
      await act(async () => {
        starBtn.click();
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(starBtn.className).toContain("active");
      expect(container.textContent).toContain("版本一原始正文段落");
      expect(container.textContent).not.toContain("版本二全新完整正文内容");
      expect(container.querySelector(".article-title")?.textContent).toBe(artV1.displayTitle);

      expect(visibleRow()).toBe(row(artV1));
      expect(sel.toString()).toBe(selected);
      expect(container.querySelector(".selection-popover")).not.toBeNull();

      // Explicit user click on "切换查看" switches to rev-2 immediately!
      const switchBtn = Array.from(container.querySelectorAll("button")).find((b) =>
        b.textContent?.includes("切换查看")
      ) as HTMLButtonElement;
      expect(switchBtn).not.toBeUndefined();
      await act(async () => {
        switchBtn.click();
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(container.textContent).toContain("版本二全新完整正文内容");
      expect(container.querySelector(".article-title")?.textContent).toBe(artV2.displayTitle);
      expect(visibleRow()).toBe(row(artV2));
      expect(sel.isCollapsed).toBe(true);
    } finally {
      window.getSelection()?.removeAllRanges();
      Range.prototype.getBoundingClientRect = origRangeRect;
      globalThis.requestAnimationFrame = origRaf;
      globalThis.cancelAnimationFrame = origCancelRaf;
      if (prevTauriInternals === undefined) {
        delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
      } else {
        (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__ =
          prevTauriInternals;
      }
      vi.restoreAllMocks();
      platform.listArticles = origListArticles;
      platform.getArticle = origGetArticle;
      platform.listHighlights = origListHighlights;
      platform.updateArticle = origUpdateArticle;
      platform.listFeeds = origListFeeds;
      platform.getRssStats = origGetRssStats;
    }
  });

  it.each([false, true])("App keeps both surfaces on the selected version during automatic full text (upgraded=%s)", async (upgraded) => {
    const artV1: ArticleDetail = {
      id: "art-p1b2-race",
      canonicalUrl: "https://example.com/p1b2-race",
      originalUrl: "https://example.com/p1b2-race",
      title: "P1-B-2 自动追齐保护测试",
      displayTitle: "P1-B-2 自动追齐保护测试",
      author: "Kuu",
      siteName: "example.com",
      publishedAt: "2026-12-27",
      clippedAt: 2000,
      updatedAt: 2000,
      status: "inbox",
      sourceType: "rss",
      excerpt: "简短摘要",
      displayExcerpt: "简短摘要",
      wordCount: 30,
      readingTimeMin: 1,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 0,
      contentMarkdown: "这是一段简短的摘要正文，用于触发自动补全。",
      contentHtml: "",
      contentRevision: 1,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    };
    const artV2: ArticleDetail = {
      ...artV1,
      contentRevision: 2,
      wordCount: 500,
      excerpt: "版本二全文摘要",
      displayExcerpt: "版本二全文摘要",
      displayTitle: "升级后的展示标题",
      contentMarkdown: "版本二完整正文内容，不应在划词进行中强制替换。",
      updatedAt: 3000,
    };

    let resolveReloadV2!: (art: ArticleDetail | null) => void;
    let resolveAutoFetch!: (res: {
      article: ArticleDetail;
      upgraded: boolean;
      reason: string | null;
      mediaQueuedCount: number;
    }) => void;
    let getArticleCall = 0;

    const origListArticles = platform.listArticles.bind(platform);
    const origGetArticle = platform.getArticle.bind(platform);
    const origListHighlights = platform.listHighlights.bind(platform);
    const origFetchAuto = platform.fetchArticleFullTextAuto.bind(platform);
    const origListFeeds = platform.listFeeds.bind(platform);
    const origGetRssStats = platform.getRssStats.bind(platform);
    const origRangeRect = Range.prototype.getBoundingClientRect;
    const origRaf = globalThis.requestAnimationFrame;
    const origCancelRaf = globalThis.cancelAnimationFrame;

    globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
      cb(0);
      return 1;
    }) as typeof requestAnimationFrame;
    globalThis.cancelAnimationFrame = (() => {}) as typeof cancelAnimationFrame;
    Range.prototype.getBoundingClientRect = () =>
      ({
        left: 100,
        top: 120,
        right: 220,
        bottom: 140,
        width: 120,
        height: 20,
        x: 100,
        y: 120,
        toJSON: () => ({}),
      }) as DOMRect;

    vi.spyOn(platform, "listFeeds").mockResolvedValue([]);
    vi.spyOn(platform, "getRssStats").mockResolvedValue({
      totalSubscribedArticles: 0,
      totalRssArticles: 1,
    });
    vi.spyOn(articleList, "ArticleList").mockImplementation(({ items }) =>
      <div data-list="current">{items[0]?.displayTitle} / {items[0]?.displayExcerpt}</div>);
    vi.spyOn(platform, "listArticles").mockResolvedValue({
      items: [artV1],
      nextCursor: null,
      nextOffset: null,
      totalCount: 1,
      elapsedMs: 1,
    });
    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [],
      totalCount: 0,
      hasMore: false,
      elapsedMs: 1,
    });
    vi.spyOn(platform, "getArticle").mockImplementation(async (id: string) => {
      if (id !== artV1.id) return null;
      getArticleCall += 1;
      if (getArticleCall === 1) return artV1;
      return new Promise<ArticleDetail | null>((resolve) => {
        resolveReloadV2 = resolve;
      });
    });
    vi.spyOn(platform, "fetchArticleFullTextAuto").mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveAutoFetch = resolve;
        })
    );

    try {
      // Mount first, then flush the list effect's zero-delay timer.
      vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
      act(() => root.render(<App />));
      await act(async () => { await vi.advanceTimersByTimeAsync(0); });
      expect(container.textContent).toContain("这是一段简短的摘要正文");

      // A newer revision from a concurrent refresh starts a second detail read.
      if (!upgraded) {
        await act(async () => resolveAutoFetch({
          article: artV2, upgraded, reason: null, mediaQueuedCount: 0,
        }));
        expect(getArticleCall).toBe(2);
      }

      const p = container.querySelector('.kuu-prose [data-p-idx="0"]')!;
      const textNode = p.firstChild as Text;
      const range = document.createRange();
      range.setStart(textNode, 0);
      range.setEnd(textNode, 8);
      const sel = window.getSelection()!;
      sel.removeAllRanges();
      sel.addRange(range);
      if (!upgraded) {
        act(() => { p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true })); });
        await act(async () => resolveReloadV2(artV2));
        expect(container.querySelector(".selection-popover")).not.toBeNull();
      } else {
        // Keyboard-only selection before a successful response, without mouseup.
        await act(async () => resolveAutoFetch({
          article: artV2, upgraded, reason: null, mediaQueuedCount: 0,
        }));
        expect(getArticleCall).toBe(1);
      }
      expect(sel.toString()).toBe(textNode.data.slice(0, 8));
      expect(container.querySelector("[data-list]")?.textContent).toBe(artV1.displayTitle + " / " + artV1.displayExcerpt);
      expect(container.querySelector(".article-title")?.textContent).toBe(artV1.displayTitle);
      expect(container.textContent).toContain("这是一段简短的摘要正文");
      expect(container.textContent).not.toContain("版本二完整正文内容");
      expect(container.textContent).toContain("完整正文已就绪");
    } finally {
      window.getSelection()?.removeAllRanges();
      Range.prototype.getBoundingClientRect = origRangeRect;
      globalThis.requestAnimationFrame = origRaf;
      globalThis.cancelAnimationFrame = origCancelRaf;
      vi.restoreAllMocks();
      platform.listArticles = origListArticles;
      platform.getArticle = origGetArticle;
      platform.listHighlights = origListHighlights;
      platform.fetchArticleFullTextAuto = origFetchAuto;
      platform.listFeeds = origListFeeds;
      platform.getRssStats = origGetRssStats;
    }
  });
});
