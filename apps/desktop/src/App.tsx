import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  DEFAULT_READER_SETTINGS,
  KUU_EVENTS,
  type AddFeedInput,
  type AddFeedResponse,
  type ArticleContentUpdatedPayload,
  type ArticleCursor,
  type ArticleDetail,
  type ArticleEventPayload,
  type ArticleListQuery,
  type ArticleMediaResponse,
  type ArticleSummary,
  type CreateHighlightInput,
  type FeedItem,
  type FeedRefreshResult,
  type FeedRefreshedPayload,
  type FullTextFetchResult,
  type HighlightColor,
  type HighlightItem,
  type IngestServerStatus,
  type OpmlImportResult,
  type ReaderSettings,
  type RssStats,
  type UpdateFeedPatch,
} from "@kuu/shared";
import { isTauriRuntime, platform } from "./adapters/platform";
import { ArticleList } from "./components/ArticleList";
import {
  FeedsPane,
  buildFeedArticleListQuery,
  type FeedScope,
} from "./components/FeedsPane";
import { HighlightsView, type HighlightDraftState } from "./components/HighlightsView";
import { QuickClipModal } from "./components/QuickClipModal";
import {
  ReaderView,
  type JumpTarget,
  type ReaderBenchmarkBridge,
} from "./components/ReaderView";
import { SettingsModal } from "./components/SettingsModal";
import { Sidebar, type NavSection } from "./components/Sidebar";
import { StressBenchModal } from "./components/StressBenchModal";
import {
  createHighlightWriteCoordinator,
  type HighlightWriteCoordinator,
} from "./lib/highlightWriteCoordinator";

const IDLE_RELEASE_MS = 5 * 60 * 1000;
const MAX_DETAIL_RETRY_ON_CONFLICT = 3;
const FEED_REFRESH_DEBOUNCE_MS = 250;
const DEFAULT_LIST_PAGE_SIZE = 80;
const MAX_LIST_PAGE_SIZE = 200;

interface LoadedReaderState {
  article: ArticleDetail;
  highlights: HighlightItem[];
}

interface FetchArticlesOpts {
  cursor?: ArticleCursor | null;
  offset?: number | null;
  append?: boolean;
  retryDepth?: number;
  overrideStatus?: NavSection;
  overrideFeedScope?: FeedScope;
  overrideSearch?: string;
  preserveSelection?: boolean;
  targetCount?: number;
}

function buildNavArticleListQuery(
  section: NavSection,
  feedScope: FeedScope,
  activeSearch: string,
  cursor: ArticleCursor | null,
  offset: number | null,
  limit = 80
): ArticleListQuery | null {
  if (section === "highlights") return null;
  const pagination = {
    search: activeSearch || undefined,
    cursor: activeSearch ? null : cursor,
    offset: activeSearch ? (offset ?? 0) : null,
    limit,
  };
  if (section === "feeds") {
    return {
      ...buildFeedArticleListQuery(feedScope),
      ...pagination,
    };
  }
  return {
    status: section,
    ...pagination,
  };
}

export function App() {
  const [nav, setNav] = useState<NavSection>("inbox");
  const [selectedFeedScope, setSelectedFeedScope] = useState<FeedScope>("all_subscribed");
  const [feeds, setFeeds] = useState<FeedItem[]>([]);
  const [rssStats, setRssStats] = useState<RssStats | null>(null);
  const [loadingFeeds, setLoadingFeeds] = useState(false);
  const [refreshingAllFeeds, setRefreshingAllFeeds] = useState(false);
  const [refreshingFeedIds, setRefreshingFeedIds] = useState<ReadonlySet<string>>(() => new Set());
  const [focusMode, setFocusMode] = useState(false);
  const [search, setSearch] = useState("");
  const [articles, setArticles] = useState<ArticleSummary[]>([]);
  const [totalArticles, setTotalArticles] = useState(0);
  const [listElapsedMs, setListElapsedMs] = useState(0);
  const [nextCursor, setNextCursor] = useState<ArticleCursor | null>(null);
  const [nextOffset, setNextOffset] = useState<number | null>(null);
  const [loadingList, setLoadingList] = useState(false);

  const [selectedArticleId, setSelectedArticleId] = useState<string | null>(null);
  // Atomic { article, highlights } state: structurally impossible to mix Article B with Article A's highlights
  const [readerState, setReaderState] = useState<LoadedReaderState | null>(null);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [deferredClipNotice, setDeferredClipNotice] = useState<{ articleId: string } | null>(null);
  const [pendingFullTextArticleId, setPendingFullTextArticleId] = useState<string | null>(null);
  const [settings, setSettings] = useState<ReaderSettings>(DEFAULT_READER_SETTINGS);
  const [ingestStatus, setIngestStatus] = useState<IngestServerStatus | null>(null);
  const [highlightsRefreshTick, setHighlightsRefreshTick] = useState(0);
  const [highlightViewDraft, setHighlightViewDraft] = useState<HighlightDraftState | null>(null);
  const [highlightWriteError, setHighlightWriteError] = useState<string | null>(null);
  const [savingHighlightIds, setSavingHighlightIds] = useState<ReadonlySet<string>>(() => new Set());
  const [deletingHighlightIds, setDeletingHighlightIds] = useState<ReadonlySet<string>>(
    () => new Set()
  );
  const [jumpTarget, setJumpTarget] = useState<JumpTarget | null>(null);
  const [restoreScrollTop, setRestoreScrollTop] = useState<number | null>(null);

  const [showSettings, setShowSettings] = useState(false);
  const [showQuickClip, setShowQuickClip] = useState(false);
  const [showStressBench, setShowStressBench] = useState(false);

  const navRef = useRef<NavSection>(nav);
  const selectedFeedScopeRef = useRef<FeedScope>(selectedFeedScope);
  const searchRef = useRef(search);
  const articlesRef = useRef<ArticleSummary[]>(articles);
  const listSeqRef = useRef(0);
  const feedsSeqRef = useRef(0);
  const mediaFetchSeqRef = useRef(0);
  const pendingMediaRef = useRef<ArticleMediaResponse | null>(null);
  const latestKnownRevisionRef = useRef<Map<string, number>>(new Map());
  const pendingContentUpgradeRef = useRef<{ articleId: string; contentRevision: number } | null>(
    null
  );
  const pendingFeedRefreshEventsRef = useRef<FeedRefreshedPayload[]>([]);
  const articleListWriteSeqRef = useRef(0);
  const detailSeqRef = useRef(0);
  const feedRefreshDebounceRef = useRef<number | null>(null);
  // Unified per-article detail version covering BOTH article metadata and highlight mutations
  const articleDetailVersionRef = useRef<Map<string, number>>(new Map());
  const highlightCoordinatorRef = useRef<HighlightWriteCoordinator | null>(null);
  if (!highlightCoordinatorRef.current) {
    highlightCoordinatorRef.current = createHighlightWriteCoordinator();
  }
  const highlightCoordinator = highlightCoordinatorRef.current;
  const articleUpdateSeqRef = useRef(0);
  const selectedArticleIdRef = useRef<string | null>(null);
  const readerStateRef = useRef<LoadedReaderState | null>(null);
  const highlightViewDraftRef = useRef<HighlightDraftState | null>(null);
  const hasActiveNoteEditorRef = useRef(false);
  const hasActiveReadingInteractionRef = useRef(false);
  const fetchArticlesRef = useRef<(opts?: FetchArticlesOpts) => Promise<void>>(async () => {});
  const loadArticleAndHighlightsRef = useRef<
    (articleId: string | null, attempt?: number, opts?: { isAutoRefresh?: boolean }) => Promise<void>
  >(async () => {});
  const benchmarkBridgeRef = useRef<ReaderBenchmarkBridge | null>(null);
  const listScrollRef = useRef<HTMLDivElement | null>(null);

  // Explicit hidden/suspended lifecycle state so background events never resurrect unloaded heavy DOM
  // and never drop an unsaved annotation draft while the user has the note editor open.
  const idleTimerRef = useRef<number | null>(null);
  const isWindowHiddenRef = useRef(false);
  const isSuspendedRef = useRef(false);
  const dirtyWhileSuspendedRef = useRef(false);
  const lastScrollTopRef = useRef(0);

  navRef.current = nav;
  selectedFeedScopeRef.current = selectedFeedScope;
  searchRef.current = search;
  articlesRef.current = articles;
  selectedArticleIdRef.current = selectedArticleId;
  readerStateRef.current = readerState;
  highlightViewDraftRef.current = highlightViewDraft;

  const scheduleIdleRelease = useCallback(() => {
    if (idleTimerRef.current !== null) {
      window.clearTimeout(idleTimerRef.current);
    }
    idleTimerRef.current = window.setTimeout(() => {
      idleTimerRef.current = null;
      if (!isWindowHiddenRef.current || hasActiveNoteEditorRef.current) {
        return;
      }
      isSuspendedRef.current = true;
      // Invalidate ALL in-flight article detail/update requests so none can resurrect heavy DOM
      detailSeqRef.current += 1;
      setReaderState(null);
    }, IDLE_RELEASE_MS);
  }, []);

  const shouldDeferAutoContentSwap = useCallback((): boolean => {
    return (
      hasActiveNoteEditorRef.current ||
      hasActiveReadingInteractionRef.current ||
      lastScrollTopRef.current > 120
    );
  }, []);

  const recordPendingContentUpgrade = useCallback((articleId: string, contentRevision: number) => {
    const existingPending = pendingContentUpgradeRef.current;
    if (
      !existingPending ||
      existingPending.articleId !== articleId ||
      contentRevision > existingPending.contentRevision
    ) {
      pendingContentUpgradeRef.current = { articleId, contentRevision };
    }
    if (selectedArticleIdRef.current === articleId) {
      setPendingFullTextArticleId(articleId);
    }
  }, []);

  const handleReadingInteractionChange = useCallback((busy: boolean) => {
    hasActiveReadingInteractionRef.current = busy;
  }, []);

  const handleEditingDraftChange = useCallback(
    (editing: boolean) => {
      hasActiveNoteEditorRef.current = editing;
      if (!editing) {
        const pendingUpgrade = pendingContentUpgradeRef.current;
        if (
          pendingUpgrade &&
          !isSuspendedRef.current &&
          !hasActiveReadingInteractionRef.current &&
          lastScrollTopRef.current <= 120 &&
          pendingUpgrade.articleId === selectedArticleIdRef.current
        ) {
          pendingContentUpgradeRef.current = null;
          setPendingFullTextArticleId(null);
          const mounted = readerStateRef.current;
          if (
            !mounted ||
            mounted.article.id !== pendingUpgrade.articleId ||
            pendingUpgrade.contentRevision > mounted.article.contentRevision
          ) {
            void loadArticleAndHighlightsRef.current(pendingUpgrade.articleId, 0, {
              isAutoRefresh: true,
            });
          }
        }
        if (isWindowHiddenRef.current && !isSuspendedRef.current) {
          scheduleIdleRelease();
        }
      }
    },
    [scheduleIdleRelease]
  );

  const bumpArticleDetailVersion = useCallback((articleId: string | null | undefined) => {
    if (!articleId) return;
    articleDetailVersionRef.current.set(
      articleId,
      (articleDetailVersionRef.current.get(articleId) ?? 0) + 1
    );
  }, []);

  const recordKnownRevision = useCallback((articleId: string, revision: number) => {
    const prev = latestKnownRevisionRef.current.get(articleId) ?? 0;
    if (revision > prev) {
      latestKnownRevisionRef.current.set(articleId, revision);
    }
  }, []);

  useEffect(() => {
    document.documentElement.setAttribute("data-theme", settings.theme);
  }, [settings.theme]);

  const fetchFeeds = useCallback(async () => {
    const seq = ++feedsSeqRef.current;
    setLoadingFeeds(true);
    try {
      const [list, stats] = await Promise.all([
        platform.listFeeds(),
        platform.getRssStats().catch((err) => {
          console.error("[kuu] getRssStats failed:", err);
          return null;
        }),
      ]);
      if (seq === feedsSeqRef.current) {
        setFeeds(list);
        if (stats !== null) {
          setRssStats(stats);
        }
      }
    } catch (err) {
      console.error("[kuu] listFeeds failed:", err);
    } finally {
      if (seq === feedsSeqRef.current) {
        setLoadingFeeds(false);
      }
    }
  }, []);

  useEffect(() => {
    platform.getSettings().then(setSettings).catch(console.error);
    platform.getIngestStatus().then(setIngestStatus).catch(console.error);
    void fetchFeeds();
  }, [fetchFeeds]);

  useEffect(() => {
    if (nav === "feeds") {
      void fetchFeeds();
    }
  }, [nav, fetchFeeds]);

  // Single App-level subscriber synchronizing highlight mutations, per-ID busy locks,
  // persisted HighlightsView drafts, and cross-view error banners across ReaderView & HighlightsView.
  useEffect(() => {
    return highlightCoordinator.subscribe((event) => {
      if (event.type === "state") {
        setSavingHighlightIds(event.savingIds);
        setDeletingHighlightIds(event.deletingIds);
        return;
      }
      if (event.type === "updated") {
        const { id, item, submittedNote, draftRevisionAtSubmit, source } = event;
        setHighlightWriteError(null);
        bumpArticleDetailVersion(item.articleId);
        setReaderState((prev) =>
          prev && prev.article.id === item.articleId
            ? {
                ...prev,
                highlights: prev.highlights.map((h) => (h.id === id ? item : h)),
              }
            : prev
        );
        setHighlightViewDraft((prev) => {
          if (!prev || prev.highlight.id !== id) return prev;
          if (source === "reader") {
            if (submittedNote === undefined) {
              return { ...prev, highlight: item };
            }
            // Only clear an older HighlightsView draft if it already existed at ReaderView submit time
            // and was NOT modified afterwards; newer drafts survive with updated DB baseline.
            if (draftRevisionAtSubmit !== undefined && prev.revision === draftRevisionAtSubmit) {
              return null;
            }
            return { ...prev, highlight: item };
          }
          if (
            submittedNote !== undefined &&
            prev.draftNote === submittedNote &&
            (draftRevisionAtSubmit === undefined || prev.revision === draftRevisionAtSubmit)
          ) {
            return null;
          }
          return { ...prev, highlight: item };
        });
        if (source === "reader") {
          setHighlightsRefreshTick((t) => t + 1);
        }
        return;
      }
      if (event.type === "article-deleted") {
        setHighlightViewDraft((prev) =>
          prev?.highlight.articleId === event.articleId ? null : prev
        );
        return;
      }
      if (event.type === "deleted") {
        const { id, articleId, deleted, source } = event;
        setHighlightWriteError(null);
        bumpArticleDetailVersion(articleId);
        articleListWriteSeqRef.current += 1;
        setHighlightViewDraft((prev) => (prev?.highlight.id === id ? null : prev));
        setReaderState((prev) =>
          prev && (!articleId || prev.article.id === articleId)
            ? { ...prev, highlights: prev.highlights.filter((h) => h.id !== id) }
            : prev
        );
        if (deleted && articleId) {
          setArticles((prev) =>
            prev.map((a) =>
              a.id === articleId
                ? { ...a, highlightCount: Math.max(0, a.highlightCount - 1) }
                : a
            )
          );
        }
        if (source === "reader") {
          setHighlightsRefreshTick((t) => t + 1);
        }
        return;
      }
      if (event.type === "error") {
        const prefix = event.op === "update" ? "保存批注失败：" : "删除高亮失败：";
        setHighlightWriteError(`${prefix}${event.message}`);
      }
    });
  }, [highlightCoordinator, bumpArticleDetailVersion]);

  // Decoupled from selectedArticleId so selecting an article NEVER resets virtual list pagination!
  // Fenced by articleListWriteSeqRef so stale list reads NEVER overwrite fresher highlightCount mutations.
  // When refreshing with >200 loaded items, loops with page size <=200 (Rust backend cap) until reaching
  // targetCount or exhausting the data source, then commits atomically without any 1,000-item truncation.
  const fetchArticles = useCallback(async (opts: FetchArticlesOpts = {}) => {
    const activeSection = opts.overrideStatus ?? navRef.current;
    const activeFeedScope = opts.overrideFeedScope ?? selectedFeedScopeRef.current;
    const activeSearch = (opts.overrideSearch ?? searchRef.current).trim();
    if (activeSection === "highlights") return;

    const seq = ++listSeqRef.current;
    const writeVerAtStart = articleListWriteSeqRef.current;
    const isAppend = Boolean(opts.append);
    const retryDepth = opts.retryDepth ?? 0;
    const desiredTotal = !isAppend
      ? Math.max(DEFAULT_LIST_PAGE_SIZE, opts.targetCount ?? DEFAULT_LIST_PAGE_SIZE)
      : DEFAULT_LIST_PAGE_SIZE;

    setLoadingList(true);
    try {
      const retryOnWriteConflict = () => {
        if (!isAppend && retryDepth < 2) {
          void fetchArticlesRef.current({
            cursor: null,
            offset: 0,
            append: false,
            retryDepth: retryDepth + 1,
            overrideStatus: opts.overrideStatus,
            overrideFeedScope: opts.overrideFeedScope,
            overrideSearch: opts.overrideSearch,
            preserveSelection: opts.preserveSelection,
            targetCount: opts.targetCount,
          });
        }
      };

      const collected: ArticleSummary[] = [];
      let currentCursor: ArticleCursor | null = opts.cursor ?? null;
      let currentOffset: number | null = opts.offset ?? 0;
      let lastTotalCount = 0;
      let totalElapsedMs = 0;
      let lastNextCursor: ArticleCursor | null = null;
      let lastNextOffset: number | null = null;

      while (true) {
        const remaining = isAppend ? DEFAULT_LIST_PAGE_SIZE : desiredTotal - collected.length;
        if (remaining <= 0) break;
        const pageLimit = Math.min(MAX_LIST_PAGE_SIZE, remaining);
        const query = buildNavArticleListQuery(
          activeSection,
          activeFeedScope,
          activeSearch,
          activeSearch ? null : currentCursor,
          activeSearch ? currentOffset : null,
          pageLimit
        );
        if (!query) return;

        const page = await platform.listArticles(query);
        if (seq !== listSeqRef.current) return;

        // A highlight/article write committed while this list read was in flight: discard stale snapshot
        if (articleListWriteSeqRef.current !== writeVerAtStart) {
          retryOnWriteConflict();
          return;
        }

        collected.push(...page.items);
        lastTotalCount = page.totalCount;
        totalElapsedMs += page.elapsedMs;
        lastNextCursor = page.nextCursor;
        lastNextOffset = page.nextOffset;

        if (isAppend || collected.length >= desiredTotal || page.items.length === 0) {
          break;
        }
        if (activeSearch) {
          if (
            page.nextOffset === null ||
            (currentOffset !== null && page.nextOffset <= currentOffset)
          ) {
            break;
          }
          currentOffset = page.nextOffset;
        } else {
          if (
            page.nextCursor === null ||
            (currentCursor !== null &&
              page.nextCursor.clippedAt === currentCursor.clippedAt &&
              page.nextCursor.id === currentCursor.id)
          ) {
            break;
          }
          currentCursor = page.nextCursor;
        }
      }

      const finalItems =
        !isAppend && collected.length > MAX_LIST_PAGE_SIZE
          ? (() => {
              const seen = new Set<string>();
              const deduped: ArticleSummary[] = [];
              for (const item of collected) {
                if (!seen.has(item.id)) {
                  seen.add(item.id);
                  deduped.push(item);
                }
              }
              return deduped;
            })()
          : collected;

      setArticles((prev) => (isAppend ? [...prev, ...finalItems] : finalItems));
      setTotalArticles(lastTotalCount);
      setListElapsedMs(totalElapsedMs);
      setNextCursor(lastNextCursor);
      setNextOffset(lastNextOffset);

      if (
        !isAppend &&
        !opts.preserveSelection &&
        !selectedArticleIdRef.current &&
        finalItems.length > 0
      ) {
        setSelectedArticleId(finalItems[0].id);
      }
    } catch (err) {
      console.error("[kuu] listArticles failed:", err);
    } finally {
      if (seq === listSeqRef.current) setLoadingList(false);
    }
  }, []);

  useEffect(() => {
    fetchArticlesRef.current = fetchArticles;
  }, [fetchArticles]);

  const activeFeedScopeForList = nav === "feeds" ? selectedFeedScope : "";

  useEffect(() => {
    if (nav === "highlights") return;
    // Immediately invalidate in-flight list requests and reset stale cursors before debounce fires
    listSeqRef.current += 1;
    setNextCursor(null);
    setNextOffset(null);
    const timer = window.setTimeout(() => {
      fetchArticles({ cursor: null, offset: 0, append: false });
    }, search ? 120 : 0);
    return () => window.clearTimeout(timer);
  }, [fetchArticles, nav, activeFeedScopeForList, search]);

  // Race-safe atomic article + highlights loader: checks unified per-article detail version BEFORE
  // committing state so stale reads NEVER clobber fresher article metadata OR highlight writes,
  // and surfaces explicit error + retry UI when loading fails or retries exhaust.
  const loadArticleAndHighlights = useCallback(
    async (
      articleId: string | null,
      attempt = 0,
      opts?: { isAutoRefresh?: boolean }
    ) => {
      const seq = ++detailSeqRef.current;
      if (!articleId || isSuspendedRef.current) {
        pendingMediaRef.current = null;
        pendingContentUpgradeRef.current = null;
        setReaderState(null);
        setDetailError(null);
        return;
      }

      if (pendingMediaRef.current && pendingMediaRef.current.articleId !== articleId) {
        pendingMediaRef.current = null;
      }
      if (
        pendingContentUpgradeRef.current &&
        pendingContentUpgradeRef.current.articleId !== articleId
      ) {
        pendingContentUpgradeRef.current = null;
      }

      // Immediately clear mismatched previous article when switching targets so UI never shows stale A while B fails
      if (readerStateRef.current && readerStateRef.current.article.id !== articleId) {
        setReaderState(null);
        setPendingFullTextArticleId(null);
        lastScrollTopRef.current = 0;
      }
      setDetailError(null);

      const verAtStart = articleDetailVersionRef.current.get(articleId) ?? 0;
      try {
        const detail = await platform.getArticle(articleId);
        if (
          isSuspendedRef.current ||
          seq !== detailSeqRef.current ||
          selectedArticleIdRef.current !== articleId
        ) {
          return;
        }
        if (!detail) {
          setReaderState(null);
          setDetailError("未找到该文章，可能已被删除。");
          return;
        }

        const allHighlights: HighlightItem[] = [];
        let offset = 0;
        while (true) {
          const page = await platform.listHighlights({ articleId, limit: 1000, offset });
          if (
            isSuspendedRef.current ||
            seq !== detailSeqRef.current ||
            selectedArticleIdRef.current !== articleId
          ) {
            return;
          }
          allHighlights.push(...page.items);
          if (!page.hasMore || page.items.length === 0) break;
          offset += page.items.length;
        }

        // Verify unified article+highlight write version BEFORE committing either article or highlights
        const currentVer = articleDetailVersionRef.current.get(articleId) ?? 0;
        if (currentVer !== verAtStart) {
          if (attempt < MAX_DETAIL_RETRY_ON_CONFLICT) {
            void loadArticleAndHighlights(articleId, attempt + 1, opts);
          } else {
            setDetailError("文章状态同步冲突，未能完成最新加载，请点击重试。");
          }
          return;
        }

        let finalDetail = detail;
        const pendingMedia = pendingMediaRef.current;
        if (
          pendingMedia &&
          pendingMedia.articleId === detail.id &&
          pendingMedia.contentRevision === detail.contentRevision
        ) {
          finalDetail = {
            ...detail,
            leadImageHash: pendingMedia.leadImageHash ?? detail.leadImageHash,
            mediaMap: {
              ...detail.mediaMap,
              ...pendingMedia.mediaMap,
            },
          };
          pendingMediaRef.current = null;
        }

        // Never commit an older contentRevision if ARTICLE_CONTENT_UPDATED already announced a newer one
        const latestKnownRev = latestKnownRevisionRef.current.get(articleId) ?? 0;
        if (finalDetail.contentRevision < latestKnownRev) {
          if (
            shouldDeferAutoContentSwap() &&
            readerStateRef.current?.article.id === articleId
          ) {
            recordPendingContentUpgrade(articleId, latestKnownRev);
            return;
          }
          if (attempt < MAX_DETAIL_RETRY_ON_CONFLICT) {
            void loadArticleAndHighlights(articleId, attempt + 1, opts);
          } else {
            setDetailError("文章正文正在更新，未能同步至最新版本，请点击重试。");
          }
          return;
        }
        recordKnownRevision(articleId, finalDetail.contentRevision);

        // P1-B: Final pre-commit interaction check for automatic reloads!
        // If user started selecting text / editing / scrolling AFTER the auto-reload began,
        // keep current reader content untouched and surface the non-disruptive ready banner instead.
        const mountedNow = readerStateRef.current;
        if (
          opts?.isAutoRefresh &&
          mountedNow &&
          mountedNow.article.id === finalDetail.id &&
          finalDetail.contentRevision > mountedNow.article.contentRevision &&
          shouldDeferAutoContentSwap()
        ) {
          recordPendingContentUpgrade(finalDetail.id, finalDetail.contentRevision);
          setArticles((prev) =>
            prev.some(
              (a) =>
                a.id === finalDetail.id &&
                (a.excerpt !== finalDetail.excerpt ||
                  a.wordCount !== finalDetail.wordCount ||
                  a.readingTimeMin !== finalDetail.readingTimeMin)
            )
              ? prev.map((a) =>
                  a.id === finalDetail.id
                    ? {
                        ...a,
                        excerpt: finalDetail.excerpt,
                        wordCount: finalDetail.wordCount,
                        readingTimeMin: finalDetail.readingTimeMin,
                        updatedAt: finalDetail.updatedAt,
                      }
                    : a
                )
              : prev
          );
          return;
        }

        if (
          pendingContentUpgradeRef.current &&
          pendingContentUpgradeRef.current.articleId === finalDetail.id &&
          pendingContentUpgradeRef.current.contentRevision <= finalDetail.contentRevision
        ) {
          pendingContentUpgradeRef.current = null;
          setPendingFullTextArticleId((prev) => (prev === finalDetail.id ? null : prev));
        }

        setDetailError(null);
        setReaderState({ article: finalDetail, highlights: allHighlights });
        setArticles((prev) =>
          prev.some(
            (a) =>
              a.id === finalDetail.id &&
              (a.excerpt !== finalDetail.excerpt ||
                a.wordCount !== finalDetail.wordCount ||
                a.readingTimeMin !== finalDetail.readingTimeMin)
          )
            ? prev.map((a) =>
                a.id === finalDetail.id
                  ? {
                      ...a,
                      excerpt: finalDetail.excerpt,
                      wordCount: finalDetail.wordCount,
                      readingTimeMin: finalDetail.readingTimeMin,
                      updatedAt: finalDetail.updatedAt,
                    }
                  : a
              )
            : prev
        );
      } catch (err) {
        console.error("[kuu] loadArticle failed:", err);
        if (
          !isSuspendedRef.current &&
          seq === detailSeqRef.current &&
          selectedArticleIdRef.current === articleId
        ) {
          const msg = err instanceof Error ? err.message : String(err);
          setDetailError(`加载文章失败：${msg}`);
        }
      }
    },
    [recordKnownRevision]
  );

  useEffect(() => {
    loadArticleAndHighlightsRef.current = loadArticleAndHighlights;
  }, [loadArticleAndHighlights]);

  useEffect(() => {
    if (isSuspendedRef.current) return;
    loadArticleAndHighlights(selectedArticleId);
  }, [selectedArticleId, loadArticleAndHighlights]);

  // Race-free Tauri event listener lifecycle using shared KUU_EVENTS + ArticleEventPayload contract
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    const unlisteners: Array<() => void> = [];

    const register = (promise: Promise<() => void>) => {
      promise.then((unlisten) => {
        if (disposed) {
          unlisten();
        } else {
          unlisteners.push(unlisten);
        }
      });
    };

    register(
      listen<ArticleEventPayload>(KUU_EVENTS.ARTICLE_CLIPPED, (event) => {
        if (isSuspendedRef.current) {
          dirtyWhileSuspendedRef.current = true;
          return;
        }
        articleListWriteSeqRef.current += 1;
        fetchArticlesRef.current({ cursor: null, offset: 0, append: false });
        const clippedId = event.payload?.articleId;
        if (clippedId) {
          // Never interrupt an active annotation editor with an unsolicited article switch or reload
          if (hasActiveNoteEditorRef.current) {
            setDeferredClipNotice({ articleId: clippedId });
            return;
          }
          setDeferredClipNotice(null);
          if (selectedArticleIdRef.current === clippedId) {
            loadArticleAndHighlights(clippedId);
          } else {
            setSelectedArticleId(clippedId);
          }
        }
      })
    );

    register(
      listen<ArticleEventPayload>(KUU_EVENTS.ARTICLE_MEDIA_READY, (event) => {
        if (isSuspendedRef.current) {
          dirtyWhileSuspendedRef.current = true;
          return;
        }
        const readyId = event.payload?.articleId;
        if (!readyId || readyId !== selectedArticleIdRef.current) return;
        const mediaSeq = ++mediaFetchSeqRef.current;
        void platform
          .getArticleMedia(readyId)
          .then((media) => {
            if (
              disposed ||
              isSuspendedRef.current ||
              !media ||
              mediaSeq !== mediaFetchSeqRef.current ||
              selectedArticleIdRef.current !== readyId
            ) {
              return;
            }
            const mounted = readerStateRef.current;
            recordKnownRevision(readyId, media.contentRevision);
            if (!mounted || mounted.article.id !== readyId) {
              pendingMediaRef.current = media;
              return;
            }
            if (media.contentRevision === mounted.article.contentRevision) {
              pendingMediaRef.current = null;
              setReaderState((prev) => {
                if (
                  !prev ||
                  prev.article.id !== readyId ||
                  prev.article.contentRevision !== media.contentRevision
                ) {
                  return prev;
                }
                return {
                  ...prev,
                  article: {
                    ...prev.article,
                    leadImageHash: media.leadImageHash ?? prev.article.leadImageHash,
                    mediaMap: {
                      ...prev.article.mediaMap,
                      ...media.mediaMap,
                    },
                  },
                };
              });
            } else if (!shouldDeferAutoContentSwap()) {
              pendingContentUpgradeRef.current = null;
              setPendingFullTextArticleId(null);
              void loadArticleAndHighlights(readyId, 0, { isAutoRefresh: true });
            } else {
              recordPendingContentUpgrade(readyId, media.contentRevision);
            }
          })
          .catch((err) => {
            console.error("[kuu] getArticleMedia failed:", err);
          });
      })
    );

    register(
      listen<ArticleContentUpdatedPayload>(KUU_EVENTS.ARTICLE_CONTENT_UPDATED, (event) => {
        const updatedId = event.payload?.articleId;
        const newRevision = event.payload?.contentRevision;
        if (!updatedId || typeof newRevision !== "number") return;

        // Always record highest known revision even if initial load is still in flight or suspended
        recordKnownRevision(updatedId, newRevision);

        if (isSuspendedRef.current) {
          dirtyWhileSuspendedRef.current = true;
          return;
        }

        if (updatedId !== selectedArticleIdRef.current) {
          // P2-6: Locally refresh non-selected list item metadata only if response revision is still freshest
          if (articlesRef.current.some((a) => a.id === updatedId)) {
            void platform
              .getArticle(updatedId)
              .then((fresh) => {
                if (!fresh || isSuspendedRef.current) return;
                const latestRev = latestKnownRevisionRef.current.get(updatedId) ?? 0;
                if (fresh.contentRevision < latestRev) return;
                recordKnownRevision(updatedId, fresh.contentRevision);
                articleListWriteSeqRef.current += 1;
                setArticles((prev) =>
                  prev.map((a) =>
                    a.id === updatedId
                      ? {
                          ...a,
                          excerpt: fresh.excerpt,
                          wordCount: fresh.wordCount,
                          readingTimeMin: fresh.readingTimeMin,
                          updatedAt: fresh.updatedAt,
                        }
                      : a
                  )
                );
              })
              .catch(() => {});
          }
          return;
        }
        const mounted = readerStateRef.current;
        if (!mounted || mounted.article.id !== updatedId) return;
        if (newRevision <= mounted.article.contentRevision) return;

        if (shouldDeferAutoContentSwap()) {
          recordPendingContentUpgrade(updatedId, newRevision);
          return;
        }

        pendingContentUpgradeRef.current = null;
        setPendingFullTextArticleId(null);
        void loadArticleAndHighlights(updatedId, 0, { isAutoRefresh: true });
      })
    );

    register(
      listen<FeedRefreshedPayload>(KUU_EVENTS.FEED_REFRESHED, (event) => {
        if (isSuspendedRef.current) {
          dirtyWhileSuspendedRef.current = true;
          return;
        }
        if (event.payload) {
          pendingFeedRefreshEventsRef.current.push(event.payload);
        }
        if (feedRefreshDebounceRef.current !== null) {
          window.clearTimeout(feedRefreshDebounceRef.current);
        }
        feedRefreshDebounceRef.current = window.setTimeout(() => {
          feedRefreshDebounceRef.current = null;
          const batch = pendingFeedRefreshEventsRef.current;
          pendingFeedRefreshEventsRef.current = [];
          if (disposed || isSuspendedRef.current) return;

          void fetchFeeds();

          // Pure 304 / zero additions & zero new links: skip article list reload to preserve pagination
          const totalAdded = batch.reduce((sum, p) => sum + (p.addedCount || 0), 0);
          const totalLinked = batch.reduce((sum, p) => sum + (p.linkedCount || 0), 0);
          if (totalAdded === 0 && totalLinked === 0) return;

          const currentNav = navRef.current;
          if (currentNav === "inbox") {
            if (totalAdded === 0) return;
            void fetchArticlesRef.current({
              cursor: null,
              offset: 0,
              append: false,
              preserveSelection: true,
              targetCount: articlesRef.current.length,
            });
            return;
          }

          if (currentNav === "feeds") {
            const scope = selectedFeedScopeRef.current;
            const affectsCurrentScope =
              scope === "all_subscribed" ||
              scope === "all_rss" ||
              batch.some(
                (p) =>
                  p.feedId === scope && ((p.addedCount || 0) > 0 || (p.linkedCount || 0) > 0)
              );
            if (!affectsCurrentScope) return;
            void fetchArticlesRef.current({
              cursor: null,
              offset: 0,
              append: false,
              preserveSelection: true,
              targetCount: articlesRef.current.length,
            });
          }
        }, FEED_REFRESH_DEBOUNCE_MS);
      })
    );

    register(
      listen(KUU_EVENTS.WINDOW_HIDDEN, () => {
        isWindowHiddenRef.current = true;
        scheduleIdleRelease();
      })
    );

    register(
      listen(KUU_EVENTS.WINDOW_SHOWN, () => {
        isWindowHiddenRef.current = false;
        if (idleTimerRef.current !== null) {
          window.clearTimeout(idleTimerRef.current);
          idleTimerRef.current = null;
        }
        if (isSuspendedRef.current) {
          isSuspendedRef.current = false;
          const needsListRefresh = dirtyWhileSuspendedRef.current;
          dirtyWhileSuspendedRef.current = false;
          if (needsListRefresh) {
            void fetchFeeds();
            fetchArticlesRef.current({ cursor: null, offset: 0, append: false, preserveSelection: true });
          }
          if (selectedArticleIdRef.current) {
            setRestoreScrollTop(lastScrollTopRef.current);
            loadArticleAndHighlights(selectedArticleIdRef.current);
          }
        }
      })
    );

    return () => {
      disposed = true;
      if (idleTimerRef.current !== null) {
        window.clearTimeout(idleTimerRef.current);
        idleTimerRef.current = null;
      }
      if (feedRefreshDebounceRef.current !== null) {
        window.clearTimeout(feedRefreshDebounceRef.current);
        feedRefreshDebounceRef.current = null;
      }
      pendingFeedRefreshEventsRef.current = [];
      unlisteners.forEach((u) => u());
    };
  }, [fetchFeeds, loadArticleAndHighlights, recordKnownRevision, scheduleIdleRelease]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key === "\\") {
        e.preventDefault();
        setFocusMode((v) => !v);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const handleUpdateSettings = async (patch: Partial<ReaderSettings>) => {
    setSettings((prev) => ({ ...prev, ...patch }));
    const updated = await platform.updateSettings(patch);
    setSettings(updated);
  };

  const handleUpdateArticle = async (patch: {
    status?: "inbox" | "library" | "archive" | "trash";
    isStarred?: boolean;
    title?: string;
  }) => {
    const current = readerStateRef.current;
    if (!current || current.article.id !== selectedArticleIdRef.current) return;
    const targetId = current.article.id;
    const updateSeq = ++articleUpdateSeqRef.current;
    const updated = await platform.updateArticle(targetId, patch);
    bumpArticleDetailVersion(targetId);
    articleListWriteSeqRef.current += 1;
    if (
      !isSuspendedRef.current &&
      updateSeq === articleUpdateSeqRef.current &&
      selectedArticleIdRef.current === targetId
    ) {
      const mountedBefore = readerStateRef.current;
      const pendingNewerRev =
        mountedBefore &&
        mountedBefore.article.id === targetId &&
        updated.contentRevision > mountedBefore.article.contentRevision
          ? updated.contentRevision
          : null;
      if (pendingNewerRev !== null) {
        recordKnownRevision(targetId, pendingNewerRev);
        recordPendingContentUpgrade(targetId, pendingNewerRev);
      }
      setReaderState((prev) => {
        if (!prev || prev.article.id !== targetId) return prev;
        // Metadata updates (star/archive/library/title) NEVER silently swap out a newer pending contentRevision
        if (prev.article.contentRevision !== updated.contentRevision) {
          return {
            ...prev,
            article: {
              ...prev.article,
              status: updated.status,
              isStarred: updated.isStarred,
              title: updated.title,
              tags: updated.tags,
              scrollProgress: updated.scrollProgress,
              updatedAt: updated.updatedAt,
            },
          };
        }
        return { ...prev, article: updated };
      });
    }
    if (!isSuspendedRef.current) {
      fetchArticlesRef.current({ cursor: null, offset: 0, append: false });
    }
  };

  const handleDeleteArticle = async () => {
    const current = readerStateRef.current;
    if (!current || current.article.id !== selectedArticleIdRef.current) return;
    const id = current.article.id;
    await platform.deleteArticle(id);
    highlightCoordinator.notifyArticleDeleted(id);
    latestKnownRevisionRef.current.delete(id);
    bumpArticleDetailVersion(id);
    articleListWriteSeqRef.current += 1;
    if (selectedArticleIdRef.current === id) {
      setReaderState(null);
      setSelectedArticleId(null);
    }
    setHighlightViewDraft((prev) => (prev?.highlight.articleId === id ? null : prev));
    setHighlightsRefreshTick((t) => t + 1);
    void fetchFeeds();
    fetchArticlesRef.current({ cursor: null, offset: 0, append: false });
  };

  const handleCreateHighlight = async (input: CreateHighlightInput): Promise<HighlightItem> => {
    const created = await platform.createHighlight(input);
    highlightCoordinator.bumpWriteEpoch();
    bumpArticleDetailVersion(input.articleId);
    articleListWriteSeqRef.current += 1;
    setReaderState((prev) =>
      prev && prev.article.id === input.articleId
        ? { ...prev, highlights: [...prev.highlights, created] }
        : prev
    );
    setHighlightsRefreshTick((t) => t + 1);
    setArticles((prev) =>
      prev.map((a) =>
        a.id === input.articleId ? { ...a, highlightCount: a.highlightCount + 1 } : a
      )
    );
    return created;
  };

  const handleUpdateHighlight = async (
    id: string,
    patch: { color?: HighlightColor; note?: string }
  ) => {
    setHighlightWriteError(null);
    const currentDraft = highlightViewDraftRef.current;
    const draftRevisionAtSubmit =
      currentDraft && currentDraft.highlight.id === id ? currentDraft.revision : undefined;
    await highlightCoordinator.updateHighlight({ id, ...patch }, "reader", {
      draftRevisionAtSubmit,
    });
  };

  // Routes through the shared HighlightWriteCoordinator so ReaderView and HighlightsView
  // enforce one per-ID save/delete mutex and share deduplicated in-flight Promises.
  const handleDeleteHighlight = async (id: string): Promise<boolean> => {
    setHighlightWriteError(null);
    const targetArticleId =
      readerStateRef.current?.highlights.find((h) => h.id === id)?.articleId ??
      readerStateRef.current?.article.id ??
      null;
    return highlightCoordinator.deleteHighlight(id, {
      articleId: targetArticleId,
      source: "reader",
    });
  };

  const applyFullTextFetchResult = useCallback(
    (
      articleId: string,
      result: FullTextFetchResult,
      allowImmediateSwapWhenInteractive: boolean
    ): FullTextFetchResult => {
      recordKnownRevision(articleId, result.article.contentRevision);
      const mounted = readerStateRef.current;
      const hasNewerRevision = Boolean(
        mounted &&
          mounted.article.id === articleId &&
          result.article.contentRevision > mounted.article.contentRevision
      );
      if (result.upgraded || hasNewerRevision) {
        bumpArticleDetailVersion(articleId);
        articleListWriteSeqRef.current += 1;
        if (!isSuspendedRef.current && selectedArticleIdRef.current === articleId) {
          const deferSwap = !allowImmediateSwapWhenInteractive && shouldDeferAutoContentSwap();
          if (deferSwap) {
            recordPendingContentUpgrade(articleId, result.article.contentRevision);
          } else if (result.upgraded) {
            pendingContentUpgradeRef.current = null;
            setPendingFullTextArticleId(null);
            setReaderState((prev) => {
              if (!prev || prev.article.id !== articleId) return prev;
              if (prev.article.contentRevision > result.article.contentRevision) return prev;
              return { ...prev, article: result.article };
            });
          } else if (!hasActiveNoteEditorRef.current) {
            pendingContentUpgradeRef.current = null;
            setPendingFullTextArticleId(null);
            void loadArticleAndHighlights(articleId, 0, {
              isAutoRefresh: !allowImmediateSwapWhenInteractive,
            });
          } else {
            recordPendingContentUpgrade(articleId, result.article.contentRevision);
          }
        }
        setArticles((prev) =>
          prev.map((a) =>
            a.id === articleId
              ? {
                  ...a,
                  excerpt: result.article.excerpt,
                  wordCount: result.article.wordCount,
                  readingTimeMin: result.article.readingTimeMin,
                  updatedAt: result.article.updatedAt,
                }
              : a
          )
        );
      }
      return result;
    },
    [
      bumpArticleDetailVersion,
      loadArticleAndHighlights,
      recordKnownRevision,
      recordPendingContentUpgrade,
      shouldDeferAutoContentSwap,
    ]
  );

  const handleFetchFullText = useCallback(
    async (articleId: string, expectedContentRevision: number): Promise<FullTextFetchResult> => {
      const result = await platform.fetchArticleFullText(articleId, expectedContentRevision);
      return applyFullTextFetchResult(articleId, result, true);
    },
    [applyFullTextFetchResult]
  );

  const handleFetchFullTextAuto = useCallback(
    async (articleId: string, expectedContentRevision: number): Promise<FullTextFetchResult> => {
      const result = await platform.fetchArticleFullTextAuto(articleId, expectedContentRevision);
      return applyFullTextFetchResult(articleId, result, false);
    },
    [applyFullTextFetchResult]
  );

  const handleSelectFeedScope = useCallback((scope: FeedScope) => {
    selectedFeedScopeRef.current = scope;
    setSelectedFeedScope(scope);
  }, []);

  const handleAddFeed = useCallback(
    async (input: AddFeedInput): Promise<AddFeedResponse> => {
      const res = await platform.addFeed(input);
      void fetchFeeds();
      if (navRef.current === "feeds" || navRef.current === "inbox") {
        void fetchArticlesRef.current({
          cursor: null,
          offset: 0,
          append: false,
          preserveSelection: hasActiveNoteEditorRef.current,
        });
      }
      return res;
    },
    [fetchFeeds]
  );

  const handleUpdateFeed = useCallback(
    async (id: string, patch: UpdateFeedPatch): Promise<FeedItem> => {
      const updated = await platform.updateFeed(id, patch);
      setFeeds((prev) => prev.map((f) => (f.id === id ? updated : f)));
      return updated;
    },
    []
  );

  // Unsubscribing preserves all saved articles and highlights; NEVER call notifyArticleDeleted!
  const handleDeleteFeed = useCallback(
    async (id: string): Promise<void> => {
      await platform.deleteFeed(id);
      setFeeds((prev) => prev.filter((f) => f.id !== id));
      void fetchFeeds();
      if (selectedFeedScopeRef.current === id) {
        selectedFeedScopeRef.current = "all_subscribed";
        setSelectedFeedScope("all_subscribed");
      } else if (navRef.current === "feeds") {
        void fetchArticlesRef.current({
          cursor: null,
          offset: 0,
          append: false,
          preserveSelection: true,
        });
      }
    },
    [fetchFeeds]
  );

  const handleRefreshFeed = useCallback(
    async (id: string): Promise<FeedRefreshResult> => {
      setRefreshingFeedIds((prev) => {
        const next = new Set(prev);
        next.add(id);
        return next;
      });
      try {
        const res = await platform.refreshFeed(id);
        void fetchFeeds();
        const hasAdded = res.addedCount > 0;
        const hasLinked = res.linkedCount > 0;
        if (hasAdded || hasLinked) {
          const currentNav = navRef.current;
          const scope = selectedFeedScopeRef.current;
          if (
            (currentNav === "inbox" && hasAdded) ||
            (currentNav === "feeds" &&
              (scope === "all_subscribed" || scope === "all_rss" || scope === id))
          ) {
            void fetchArticlesRef.current({
              cursor: null,
              offset: 0,
              append: false,
              preserveSelection: true,
              targetCount: articlesRef.current.length,
            });
          }
        }
        return res;
      } finally {
        setRefreshingFeedIds((prev) => {
          if (!prev.has(id)) return prev;
          const next = new Set(prev);
          next.delete(id);
          return next;
        });
      }
    },
    [fetchFeeds]
  );

  const handleRefreshAllFeeds = useCallback(async (): Promise<FeedRefreshResult[]> => {
    setRefreshingAllFeeds(true);
    try {
      const results = await platform.refreshAllFeeds();
      void fetchFeeds();
      const addedFeedIds = new Set(results.filter((r) => r.addedCount > 0).map((r) => r.feedId));
      const changedFeedIds = new Set(
        results.filter((r) => r.addedCount > 0 || r.linkedCount > 0).map((r) => r.feedId)
      );
      if (changedFeedIds.size > 0) {
        const currentNav = navRef.current;
        const scope = selectedFeedScopeRef.current;
        if (
          (currentNav === "inbox" && addedFeedIds.size > 0) ||
          (currentNav === "feeds" &&
            (scope === "all_subscribed" || scope === "all_rss" || changedFeedIds.has(scope)))
        ) {
          void fetchArticlesRef.current({
            cursor: null,
            offset: 0,
            append: false,
            preserveSelection: true,
            targetCount: articlesRef.current.length,
          });
        }
      }
      return results;
    } finally {
      setRefreshingAllFeeds(false);
    }
  }, [fetchFeeds]);

  const handleImportOpml = useCallback(
    async (xmlContent: string): Promise<OpmlImportResult> => {
      const res = await platform.importOpml(xmlContent);
      void fetchFeeds();
      return res;
    },
    [fetchFeeds]
  );

  const handleExportOpml = useCallback(async (): Promise<string> => {
    return platform.exportOpml();
  }, []);

  const hasMoreArticles = search.trim() ? nextOffset !== null : nextCursor !== null;

  return (
    <div className="app-shell">
      {settings.paperGrain && <div className="paper-grain-layer" aria-hidden="true" />}

      {!focusMode && (
        <Sidebar
          active={nav}
          onSelect={(section) => setNav(section)}
          ingestStatus={ingestStatus}
          onOpenQuickClip={() => setShowQuickClip(true)}
          onOpenStressBench={() => setShowStressBench(true)}
          onOpenSettings={() => setShowSettings(true)}
        />
      )}

      {nav === "highlights" ? (
        <HighlightsView
          refreshTick={highlightsRefreshTick}
          coordinator={highlightCoordinator}
          initialDraft={highlightViewDraft}
          onDraftChange={setHighlightViewDraft}
          externalError={highlightWriteError}
          onDismissExternalError={() => setHighlightWriteError(null)}
          onJumpToArticle={(articleId, pIdx) => {
            setNav("inbox");
            setJumpTarget({ articleId, paragraphIndex: pIdx });
            setSelectedArticleId(articleId);
          }}
        />
      ) : (
        <>
          {!focusMode && nav === "feeds" ? (
            <div className="middle-column-stacked">
              <FeedsPane
                feeds={feeds}
                rssStats={rssStats}
                selectedScope={selectedFeedScope}
                loading={loadingFeeds}
                refreshingAll={refreshingAllFeeds}
                refreshingFeedIds={refreshingFeedIds}
                onSelectScope={handleSelectFeedScope}
                onAddFeed={handleAddFeed}
                onUpdateFeed={handleUpdateFeed}
                onDeleteFeed={handleDeleteFeed}
                onRefreshFeed={handleRefreshFeed}
                onRefreshAllFeeds={handleRefreshAllFeeds}
                onImportOpml={handleImportOpml}
                onExportOpml={handleExportOpml}
              />
              <ArticleList
                embedded
                items={articles}
                totalCount={totalArticles}
                elapsedMs={listElapsedMs}
                selectedId={selectedArticleId}
                search={search}
                loading={loadingList}
                hasMore={hasMoreArticles}
                onSearchChange={setSearch}
                onSelect={(id) => setSelectedArticleId(id)}
                onLoadMore={() => {
                  if (search.trim()) {
                    if (nextOffset !== null) {
                      fetchArticles({ offset: nextOffset, append: true });
                    }
                  } else if (nextCursor !== null) {
                    fetchArticles({ cursor: nextCursor, append: true });
                  }
                }}
                scrollContainerRefExternal={listScrollRef}
              />
            </div>
          ) : !focusMode ? (
            <ArticleList
              items={articles}
              totalCount={totalArticles}
              elapsedMs={listElapsedMs}
              selectedId={selectedArticleId}
              search={search}
              loading={loadingList}
              hasMore={hasMoreArticles}
              onSearchChange={setSearch}
              onSelect={(id) => setSelectedArticleId(id)}
              onLoadMore={() => {
                if (search.trim()) {
                  if (nextOffset !== null) {
                    fetchArticles({ offset: nextOffset, append: true });
                  }
                } else if (nextCursor !== null) {
                  fetchArticles({ cursor: nextCursor, append: true });
                }
              }}
              scrollContainerRefExternal={listScrollRef}
            />
          ) : null}

          <ReaderView
            article={readerState?.article ?? null}
            highlights={readerState?.highlights ?? []}
            savingHighlightIds={savingHighlightIds}
            deletingHighlightIds={deletingHighlightIds}
            externalError={highlightWriteError}
            onDismissExternalError={() => setHighlightWriteError(null)}
            loadError={detailError}
            deferredClipArticleId={deferredClipNotice?.articleId ?? null}
            onOpenDeferredClip={(id) => {
              setDeferredClipNotice(null);
              if (selectedArticleIdRef.current === id) {
                void loadArticleAndHighlights(id);
              } else {
                setSelectedArticleId(id);
              }
            }}
            onDismissDeferredClip={() => setDeferredClipNotice(null)}
            onEditingDraftChange={handleEditingDraftChange}
            onReadingInteractionChange={handleReadingInteractionChange}
            pendingFullTextReady={
              pendingFullTextArticleId !== null &&
              pendingFullTextArticleId === readerState?.article.id
            }
            onApplyPendingFullText={
              selectedArticleId
                ? () => {
                    pendingContentUpgradeRef.current = null;
                    setPendingFullTextArticleId(null);
                    void loadArticleAndHighlights(selectedArticleId);
                  }
                : undefined
            }
            onDismissPendingFullText={() => {
              pendingContentUpgradeRef.current = null;
              setPendingFullTextArticleId(null);
            }}
            onRetryLoad={
              selectedArticleId
                ? () => {
                    void loadArticleAndHighlights(selectedArticleId);
                  }
                : undefined
            }
            onSyncLatestArticle={
              selectedArticleId
                ? () => {
                    void loadArticleAndHighlights(selectedArticleId);
                  }
                : undefined
            }
            settings={settings}
            focusMode={focusMode}
            jumpTarget={jumpTarget}
            restoreScrollTop={restoreScrollTop}
            onConsumeRestoreScroll={() => setRestoreScrollTop(null)}
            onScrollTopChange={(top) => {
              lastScrollTopRef.current = top;
            }}
            onClearJump={() => setJumpTarget(null)}
            onToggleFocus={() => setFocusMode((v) => !v)}
            onUpdateSettings={handleUpdateSettings}
            onUpdateArticle={handleUpdateArticle}
            onDeleteArticle={handleDeleteArticle}
            onCreateHighlight={handleCreateHighlight}
            onUpdateHighlight={handleUpdateHighlight}
            onDeleteHighlight={handleDeleteHighlight}
            onFetchFullText={handleFetchFullText}
            onFetchFullTextAuto={handleFetchFullTextAuto}
            onOpenExternalUrl={(url) => platform.openExternalUrl(url)}
            benchmarkBridgeRef={benchmarkBridgeRef}
          />
        </>
      )}

      {showSettings && (
        <SettingsModal
          settings={settings}
          ingestStatus={ingestStatus}
          onUpdateSettings={handleUpdateSettings}
          onClose={() => setShowSettings(false)}
        />
      )}

      {showQuickClip && (
        <QuickClipModal
          onClipped={(art) => {
            setNav("inbox");
            articleListWriteSeqRef.current += 1;
            if (selectedArticleIdRef.current === art.id) {
              loadArticleAndHighlights(art.id);
            } else {
              setSelectedArticleId(art.id);
            }
            fetchArticlesRef.current({
              cursor: null,
              offset: 0,
              append: false,
              overrideStatus: "inbox",
            });
          }}
          onClose={() => setShowQuickClip(false)}
        />
      )}

      {showStressBench && (
        <StressBenchModal
          benchmarkBridgeRef={benchmarkBridgeRef}
          listScrollRef={listScrollRef}
          onPrepareForBench={() => {
            // Update both refs and state synchronously so in-flight bench closures see inbox + empty search
            searchRef.current = "";
            navRef.current = "inbox";
            setSearch("");
            setNav("inbox");
          }}
          onSelectLongArticle={(id) => {
            navRef.current = "inbox";
            setNav("inbox");
            selectedArticleIdRef.current = id;
            setSelectedArticleId(id);
          }}
          onRefreshList={async () => {
            await fetchArticlesRef.current({
              cursor: null,
              offset: 0,
              append: false,
              overrideStatus: "inbox",
              overrideSearch: "",
            });
            setHighlightsRefreshTick((t) => t + 1);
          }}
          onAfterCleanup={async () => {
            selectedArticleIdRef.current = null;
            setSelectedArticleId(null);
            setReaderState(null);
            articleListWriteSeqRef.current += 1;
            await fetchArticlesRef.current({ cursor: null, offset: 0, append: false });
            setHighlightsRefreshTick((t) => t + 1);
          }}
          onClose={() => setShowStressBench(false)}
        />
      )}
    </div>
  );
}
