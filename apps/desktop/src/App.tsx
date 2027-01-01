import type { DeleteDraft } from "./lib/highlightWriteCoordinator";
import { trimNote } from "./lib/articleDisplay";
import { flushSync } from "react-dom";
import { TrashView, trashError, deletionPrompt } from "./components/TrashView";
import type { TrashItem } from "@kuu/shared";
type Draft = {
  session: string;
  articleId: string;
  generation: string;
  id: string;
  text: string;
  baseline: string;
  revision: number;
  view: "reader" | "highlights";
};
type Decision = "cancel" | "save" | "discard" | "confirm";
import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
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
import { ReaderView, type JumpTarget } from "./components/ReaderView";
import { SettingsModal } from "./components/SettingsModal";
import { Sidebar, type NavSection } from "./components/Sidebar";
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
  if (section === "highlights" || section === "trash") return null;
  const pagination = {
    excludeStress: true,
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

function syncContent(rows: ArticleSummary[], fresh: ArticleDetail, pinToReader = false): ArticleSummary[] {
  const index = rows.findIndex((row) => row.id === fresh.id);
  if (index < 0 || rows[index].trashGeneration !== fresh.trashGeneration) return rows;
  const revision = rows[index].contentRevision;
  if (pinToReader ? revision === fresh.contentRevision : revision > fresh.contentRevision) return rows;
  const { title, displayTitle, excerpt, displayExcerpt, wordCount, readingTimeMin, contentRevision,
    author, siteName, publishedAt, leadImageHash, updatedAt } = fresh;
  const next = rows.slice();
  next[index] = { ...rows[index], title, displayTitle, excerpt, displayExcerpt, wordCount, readingTimeMin,
    contentRevision, author, siteName, publishedAt, leadImageHash, updatedAt };
  return next;
}

export function useReaderSettings() {
  const [settings, setSettings] = useState<ReaderSettings>(DEFAULT_READER_SETTINGS);
  const [settingsError, setSettingsError] = useState(false);
  const confirmed = useRef(DEFAULT_READER_SETTINGS);
  // Replay only outstanding fields over the last acknowledged snapshot.
  const pending = useRef(new Set<Partial<ReaderSettings>>());
  const project = useCallback(() => {
    const next = { ...confirmed.current };
    for (const patch of pending.current) Object.assign(next, patch);
    setSettings(next);
  }, []);
  const writes = useRef(Promise.resolve());

  useEffect(() => {
    let live = true;
    writes.current = platform.getSettings().then((initial) => {
      if (!live) return;
      confirmed.current = initial;
      project();
    }).catch(() => { if (live) setSettingsError(true); });
    return () => { live = false; };
  }, [project]);

  const handleUpdateSettings = (patch: Partial<ReaderSettings>) => {
    const request = { ...patch };
    pending.current.add(request);
    project();
    writes.current = writes.current.then(async () => {
      try {
        confirmed.current = await platform.updateSettings(request);
      } catch {
        setSettingsError(true);
      } finally {
        pending.current.delete(request);
        project();
      }
    });
    return writes.current;
  };

  return { settings, settingsError, setSettingsError, handleUpdateSettings };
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
  const [nextCursor, setNextCursor] = useState<ArticleCursor | null>(null);
  const [nextOffset, setNextOffset] = useState<number | null>(null);
  const [loadingList, setLoadingList] = useState(false);

  const [selectedArticleId, setSelectedArticleId] = useState<string | null>(null);
  // Atomic { article, highlights } state: structurally impossible to mix Article B with Article A's highlights
  const [readerState, setReaderState] = useState<LoadedReaderState | null>(null);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [deferredClipNotice, setDeferredClipNotice] = useState<{ articleId: string } | null>(null);
  const [pendingFullTextArticleId, setPendingFullTextArticleId] = useState<string | null>(null);
  const { settings, settingsError, setSettingsError, handleUpdateSettings } = useReaderSettings();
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
  const drafts = useRef(new Map<string, Draft>());
  const [held, setHeld] = useState<Draft[]>([]);
  const [trashNotice, setTrashNotice] = useState("");
  const [undo, setUndo] = useState<TrashItem | null>(null);
  const [decision, setDecision] = useState<{
    text: string;
    draft: boolean;
    discard: boolean;
    resolve: (d: Decision) => void;
  } | null>(null);
  const decide = (text: string, draft = false, discard = false) =>
    new Promise<Decision>((resolve) => setDecision({ text, draft, discard, resolve }));
  const creating = useRef(0);
  const [lockedArticle, setLockedArticle] = useState<string | null>(null);
  const [editorEpoch, setEditorEpoch] = useState(0);
  const deleting = useRef<string | null>(null);
  const [previewPending, setPreviewPending] = useState(false);
  const cancelPreview = useRef(false);
  // Capture at the window, including when focus is still in the underlying textarea.
  useLayoutEffect(() => {
    if (!decision && !previewPending) return;
    const cancel = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      if (decision) {
        decision.resolve("cancel");
        setDecision(null);
      } else cancelPreview.current = true;
    };
    window.addEventListener("keydown", cancel, true);
    return () => window.removeEventListener("keydown", cancel, true);
  }, [decision, previewPending]);
  const interaction = useRef(0);
  const session = useRef(0);
  const fetchSeq = useRef(0);
  const readerDraft = (
    key: string,
    id: string,
    text: string | null,
    baseline: string,
    revision: number
  ) => {
    interaction.current++;
    if (text === null) {
      drafts.current.delete(key);
      return;
    }
    if (!readerState) return;
    const { article } = readerState;
    drafts.current.set(key, {
      session: key,
      articleId: article.id,
      generation: article.trashGeneration,
      id,
      text,
      baseline: drafts.current.get(key)?.baseline ??
        readerState.highlights.find(h => h.id === id)?.note ?? baseline,
      revision,
      view: "reader",
    });
  };
  const highlightViewDraftRef = useRef<HighlightDraftState | null>(null);
  const hasActiveNoteEditorRef = useRef(false);
  const hasActiveReadingInteractionRef = useRef(false);
  const fetchArticlesRef = useRef<(opts?: FetchArticlesOpts) => Promise<void>>(async () => {});
  const loadArticleAndHighlightsRef = useRef<
    (
      articleId: string | null,
      attempt?: number,
      opts?: { isAutoRefresh?: boolean; explicit?: boolean; epoch?: number; target?: number }
    ) => Promise<void>
  >(async () => {});

  // Explicit hidden/suspended lifecycle state so background events never resurrect unloaded heavy DOM
  // and never drop an unsaved annotation draft while the user has the note editor open.
  const idleTimerRef = useRef<number | null>(null);
  const isWindowHiddenRef = useRef(false);
  const isSuspendedRef = useRef(false);
  const dirtyWhileSuspendedRef = useRef(false);
  const lastScrollTopRef = useRef(0);
  const rememberScroll = useCallback((top: number) => {
    if (lastScrollTopRef.current !== top) interaction.current++;
    lastScrollTopRef.current = top;
  }, []);
  const retainDrafts = useCallback((id: string) => {
    const keep = Array.from(drafts.current.values()).filter(
      (x) => x.articleId === id && x.text !== x.baseline
    );
    if (keep.length)
      setHeld((prev) => [
        ...prev.filter((x) => !keep.some((k) => k.session === x.session)),
        ...keep,
      ]);
  }, []);
  const takeListDraft = useCallback((next: React.SetStateAction<HighlightDraftState | null>) => {
    const previous = highlightViewDraftRef.current;
    const value = typeof next === "function" ? next(previous) : next;
    const key = previous?.session ?? "";
    if (previous && previous.session !== value?.session) drafts.current.delete(key);
    if (value) {
      const h = value.highlight;
      const session = value.session ?? "highlights:" + h.id;
      drafts.current.set(session, {
        session,
        articleId: h.articleId,
        generation: h.trashGeneration,
        id: h.id,
        text: value.draftNote,
        baseline: h.note,
        revision: value.revision,
        view: "highlights",
      });
    }
    highlightViewDraftRef.current = value;
    setHighlightViewDraft(value);
  }, []);
  // Detach obsolete editing sessions synchronously before unmounting either view.
  const handOff = useCallback(
    (
      id: string,
      g: string,
      discarded?: DeleteDraft & Pick<Draft, "view">,
      highlightId?: string
    ) => {
      const matches = (x: Draft) =>
        x.articleId === id &&
        x.generation === g &&
        (highlightId === undefined || x.id === highlightId);
      const exact = (x: Draft) =>
        discarded &&
        matches(x) &&
        discarded.view === x.view &&
        discarded.session === x.session &&
        discarded.revision === x.revision &&
        discarded.text === x.text;
      const keep: Draft[] = [];
      for (const x of drafts.current.values()) {
        if (!matches(x)) continue;
        const revised = discarded?.session === x.session && discarded.revision !== x.revision;
        if ((x.text !== x.baseline || revised) && !exact(x)) keep.push({ ...x });
        drafts.current.delete(x.session);
      }
      setHeld((prev) => [
        ...prev.filter((x) => !exact(x) && !keep.some((k) => k.session === x.session)),
        ...keep,
      ]);
      const list = highlightViewDraftRef.current?.highlight;
      if (
        list?.articleId === id &&
        list.trashGeneration === g &&
        (highlightId === undefined || list.id === highlightId)
      ) {
        takeListDraft(null);
        if (highlightId === undefined) setEditorEpoch((n) => n + 1);
      }
      if (highlightId !== undefined) return;
      const mounted = readerStateRef.current?.article;
      if (mounted?.id === id && mounted.trashGeneration === g) {
        hasActiveNoteEditorRef.current = false;
        hasActiveReadingInteractionRef.current = false;
      }
    },
    [takeListDraft]
  );

  const invalidate = useCallback(
    (id: string, g: string, reopen = false, attempt = 0) => {
      handOff(id, g);
      setHighlightsRefreshTick((n) => n + 1);
      const mounted = readerStateRef.current?.article;
      if (mounted?.id !== id || mounted.trashGeneration !== g) return;
      detailSeqRef.current++;
      mediaFetchSeqRef.current++;
      fetchSeq.current++;
      session.current++;
      latestKnownRevisionRef.current.delete(id);
      pendingMediaRef.current = null;
      pendingContentUpgradeRef.current = null;
      setPendingFullTextArticleId(null);
      readerStateRef.current = null;
      setReaderState(null);
      if (selectedArticleIdRef.current !== id) return;
      if (reopen) {
        if (attempt > MAX_DETAIL_RETRY_ON_CONFLICT)
          setDetailError("文章状态同步冲突，未能完成最新加载，请点击重试。");
        else void loadArticleAndHighlightsRef.current(id, attempt);
      } else {
        setSelectedArticleId(null);
        setArticles((rows) => rows.filter((row) => row.id !== id || row.trashGeneration !== g));
      }
    },
    [handOff]
  );

  const staleWrite = useCallback(
    (id: string, g: string, err: unknown) => {
      if (!/StaleGeneration|ArticleUnavailable|NotFound/.test(String(err))) return false;
      invalidate(id, g, !String(err).includes("ArticleUnavailable"));
      void fetchArticlesRef.current({ preserveSelection: true });
      return true;
    },
    [invalidate]
  );

  // A timestamp, once observed, cannot be downgraded by a late response.
  const protection = useRef(
    new Map<string, Pick<ArticleSummary, "mediaPinnedAt" | "clipFrozenAt">>()
  );
  const protect = useCallback(
    <T extends Pick<ArticleSummary, "id" | "trashGeneration" | "mediaPinnedAt" | "clipFrozenAt">>(
      row: T
    ): T => {
      const key = row.trashGeneration + ":" + row.id;
      const prior = protection.current.get(key);
      if (!prior && row.clipFrozenAt == null && row.mediaPinnedAt == null) return row;
      const times = {
        clipFrozenAt: prior?.clipFrozenAt ?? row.clipFrozenAt,
        mediaPinnedAt: prior?.mediaPinnedAt ?? row.mediaPinnedAt,
      };
      protection.current.set(key, times);
      return { ...row, ...times };
    },
    []
  );
  useEffect(() => {
    const change = () => {
      const sel = window.getSelection(),
        p = document.querySelector(".kuu-prose");
      if (sel && p && (p.contains(sel.anchorNode) || p.contains(sel.focusNode)))
        interaction.current++;
    };
    document.addEventListener("selectionchange", change);
    return () => document.removeEventListener("selectionchange", change);
  }, []);
  useEffect(() => {
    session.current++;
  }, [selectedArticleId, nav]);
  useEffect(() => {
    if (undo) {
      const t = setTimeout(() => setUndo(null), 8000);
      return () => clearTimeout(t);
    }
  }, [undo]);

  navRef.current = nav;
  selectedFeedScopeRef.current = selectedFeedScope;
  searchRef.current = search;
  // All refreshes (including star/status changes) may return a newer version
  // while the reader is still showing the old body. Keep the row in step.
  const visibleArticles = useMemo(() => readerState
    ? syncContent(articles, readerState.article, true) : articles, [articles, readerState]);
  articlesRef.current = visibleArticles;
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

  const shouldDeferAutoContentSwap = useCallback((explicit = false): boolean => {
    // Keyboard selection may not have produced a mouseup or a popover.
    const selection = window.getSelection();
    const prose = document.querySelector(".kuu-prose");
    const selecting = selection && !selection.isCollapsed && prose &&
      (prose.contains(selection.anchorNode) || prose.contains(selection.focusNode));
    return (
      Boolean(selecting) ||
      hasActiveNoteEditorRef.current ||
      hasActiveReadingInteractionRef.current ||
      creating.current > 0 ||
      highlightCoordinator.getSavingIds().size > 0 ||
      Array.from(drafts.current.values()).some(
        (x) =>
          x.articleId === selectedArticleIdRef.current &&
          x.generation === readerStateRef.current?.article.trashGeneration &&
          x.text !== x.baseline
      ) ||
      (!explicit && lastScrollTopRef.current > 120)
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
    if (busy) interaction.current++;
    hasActiveReadingInteractionRef.current = busy;
  }, []);

  const handleEditingDraftChange = useCallback(
    (editing: boolean) => {
      if (editing) interaction.current++;
      hasActiveNoteEditorRef.current = editing;
      if (!editing) {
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
  // Subscribe before child passive listeners can detach a deleted editor.
  useLayoutEffect(() => {
    return highlightCoordinator.subscribe((event) => {
      if (event.type === "state") {
        setSavingHighlightIds(event.savingIds);
        setDeletingHighlightIds(event.deletingIds);
        return;
      }
      if (event.type === "updated") {
        const { id, item, submittedNote, draftRevisionAtSubmit, source } = event;
        const mounted = readerStateRef.current?.article;
        if (mounted?.id === item.articleId && mounted.trashGeneration !== item.trashGeneration)
          return;
        setHighlightWriteError(null);
        bumpArticleDetailVersion(item.articleId);
        setReaderState((prev) =>
          prev &&
          prev.article.id === item.articleId &&
          prev.article.trashGeneration === item.trashGeneration
            ? {
                ...prev,
                highlights: prev.highlights.map((h) => (h.id === id ? item : h)),
              }
            : prev
        );
        takeListDraft((prev) => {
          if (
            !prev ||
            prev.highlight.id !== id ||
            prev.highlight.trashGeneration !== item.trashGeneration
          )
            return prev;
          if (
            source === "highlights" &&
            prev.session === event.session &&
            submittedNote !== undefined &&
            prev.draftNote === submittedNote &&
            item.note === trimNote(submittedNote) &&
            prev.revision === draftRevisionAtSubmit
          )
            return null;
          return { ...prev, highlight: item };
        });
        for (const d of drafts.current.values()) {
          if (
            d.id === id &&
            d.articleId === item.articleId &&
            d.generation === item.trashGeneration
          ) {
            if (
              d.view === source &&
              d.session === event.session &&
              d.revision === draftRevisionAtSubmit &&
              d.text === submittedNote &&
              item.note === trimNote(submittedNote)
            )
              drafts.current.delete(d.session);
            else d.baseline = item.note;
          }
        }
        if (submittedNote !== undefined && item.note === trimNote(submittedNote)) {
          setHeld((prev) =>
            prev.filter(
              (d) =>
                d.session !== event.session ||
                d.revision !== draftRevisionAtSubmit ||
                d.text !== submittedNote
            )
          );
        }
        if (source === "reader") {
          setHighlightsRefreshTick((t) => t + 1);
        }
        return;
      }
      // handOff already detached just the confirmed generation before broadcasting.
      if (event.type === "article-deleted") return;
      if (event.type === "deleted") {
        const { id, articleId, deleted, source } = event;
        if (!deleted || !articleId) return;
        handOff(articleId, event.generation, event.draft && { ...event.draft, view: source }, id);
        const active = readerStateRef.current?.article;
        if (active?.id === articleId && active.trashGeneration !== event.generation) return;
        if (
          highlightViewDraftRef.current?.highlight.id === id &&
          highlightViewDraftRef.current.highlight.trashGeneration !== event.generation
        )
          return;
        setHighlightWriteError(null);
        bumpArticleDetailVersion(articleId);
        articleListWriteSeqRef.current += 1;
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
        if (
          event.articleId &&
          event.generation &&
          staleWrite(event.articleId, event.generation, event.message)
        ) {
          setHighlightWriteError("文章或高亮已变化，未保存的批注已保留。");
          return;
        }
        const prefix = event.op === "update" ? "保存批注失败：" : "删除高亮失败：";
        setHighlightWriteError(`${prefix}${event.message}`);
      }
    });
  }, [highlightCoordinator, bumpArticleDetailVersion, handOff]);

  // Decoupled from selectedArticleId so selecting an article NEVER resets virtual list pagination!
  // Fenced by articleListWriteSeqRef so stale list reads NEVER overwrite fresher highlightCount mutations.
  // When refreshing with >200 loaded items, loops with page size <=200 (Rust backend cap) until reaching
  // targetCount or exhausting the data source, then commits atomically without any 1,000-item truncation.
  const fetchArticles = useCallback(async (opts: FetchArticlesOpts = {}) => {
    const activeSection = opts.overrideStatus ?? navRef.current;
    const activeFeedScope = opts.overrideFeedScope ?? selectedFeedScopeRef.current;
    const activeSearch = searchRef.current.trim();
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
            preserveSelection: opts.preserveSelection,
            targetCount: opts.targetCount,
          });
        }
      };

      const collected: ArticleSummary[] = [];
      let currentCursor: ArticleCursor | null = opts.cursor ?? null;
      let currentOffset: number | null = opts.offset ?? 0;
      let lastTotalCount = 0;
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

      const current = readerStateRef.current?.article;
      const incoming = current && finalItems.find((x) => x.id === current.id);
      if (incoming && current && incoming.trashGeneration !== current.trashGeneration)
        invalidate(current.id, current.trashGeneration, true);
      const merged = finalItems.map(protect);
      setArticles((prev) => (isAppend ? [...prev, ...merged] : merged));
      setTotalArticles(lastTotalCount);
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
    if (nav === "highlights" || nav === "trash") {
      listSeqRef.current++;
      return;
    }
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
      opts?: { isAutoRefresh?: boolean; explicit?: boolean; epoch?: number; target?: number }
    ) => {
      const seq = ++detailSeqRef.current;
      const epoch = opts?.epoch ?? interaction.current;
      const token = session.current;
      const initial = readerStateRef.current?.article;
      if (!articleId || isSuspendedRef.current) {
        if (initial) retainDrafts(initial.id);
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
        retainDrafts(readerStateRef.current.article.id);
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
          if (initial?.id === articleId) invalidate(articleId, initial.trashGeneration);
          else setReaderState(null);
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

        // Detail and paged highlights use separate read snapshots. Never render
        // a mixed generation or reset the retry budget during recovery.
        if (token !== session.current) return;
        // An empty page carries no generation. A missing editor target can
        // likewise mean the parent disappeared between the two reads.
        // A draft may open while getMetadata is in flight. Always consult
        // the live sessions, including the last check before committing.
        const missingEditor = () =>
          Array.from(drafts.current.values()).some(
            (d) =>
              d.articleId === articleId &&
              d.generation === detail.trashGeneration &&
              !allHighlights.some((h) => h.id === d.id)
          );
        let conflict = allHighlights.some((h) => h.trashGeneration !== detail.trashGeneration);
        if (!allHighlights.length || missingEditor() || allHighlights.length < detail.highlightCount) {
          const parent = await platform.getMetadata(articleId);
          if (
            isSuspendedRef.current ||
            token !== session.current ||
            seq !== detailSeqRef.current ||
            selectedArticleIdRef.current !== articleId
          )
            return;
          if (!parent) {
            const mounted = readerStateRef.current?.article;
            if (mounted?.id === articleId) invalidate(articleId, mounted.trashGeneration);
            else {
              handOff(articleId, detail.trashGeneration);
              setSelectedArticleId(null);
              setArticles((rows) => rows.filter((row) => row.id !== articleId));
            }
            void fetchArticlesRef.current({ preserveSelection: true });
            void fetchFeeds();
            return;
          }
          conflict ||= parent.trashGeneration !== detail.trashGeneration;
        }
        const recoverConflict = () => {
          const mounted = readerStateRef.current?.article;
          if (mounted?.id === articleId) {
            // Hand off drafts and unmount stale editor state before a same-generation
            // retry can be batched into the same React commit.
            flushSync(() => invalidate(articleId, mounted.trashGeneration, true, attempt + 1));
          } else {
            handOff(articleId, detail.trashGeneration);
            if (attempt < MAX_DETAIL_RETRY_ON_CONFLICT)
              void loadArticleAndHighlights(articleId, attempt + 1, { ...opts, epoch });
            else setDetailError("文章状态同步冲突，未能完成最新加载，请点击重试。");
          }
          void fetchArticlesRef.current({ preserveSelection: true });
          void fetchFeeds();
        };
        if (conflict) return recoverConflict();

        // Verify unified article+highlight write version BEFORE committing either article or highlights
        const currentVer = articleDetailVersionRef.current.get(articleId) ?? 0;
        if (currentVer !== verAtStart) {
          if (attempt < MAX_DETAIL_RETRY_ON_CONFLICT) {
            void loadArticleAndHighlights(articleId, attempt + 1, { ...opts, epoch });
          } else {
            setDetailError("文章状态同步冲突，未能完成最新加载，请点击重试。");
          }
          return;
        }

        if (missingEditor()) return recoverConflict();

        let finalDetail = protect(detail);
        const pendingMedia = pendingMediaRef.current;
        if (
          pendingMedia &&
          pendingMedia.articleId === detail.id &&
          pendingMedia.trashGeneration === detail.trashGeneration &&
          pendingMedia.contentRevision === detail.contentRevision
        ) {
          finalDetail = {
            ...finalDetail,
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
            void loadArticleAndHighlights(articleId, attempt + 1, { ...opts, epoch });
          } else {
            setDetailError("文章正文正在更新，未能同步至最新版本，请点击重试。");
          }
          return;
        }
        recordKnownRevision(articleId, finalDetail.contentRevision);

        // One final gate for retries, refreshes, explicit swaps and version catch-up.
        const mounted = readerStateRef.current?.article;
        if (
          token !== session.current ||
          seq !== detailSeqRef.current ||
          selectedArticleIdRef.current !== articleId
        )
          return;
        if (mounted?.id === articleId) {
          if (
            initial?.trashGeneration !== mounted.trashGeneration ||
            initial.contentRevision !== mounted.contentRevision
          )
            return;
          if (mounted.trashGeneration !== detail.trashGeneration) {
            invalidate(articleId, mounted.trashGeneration, true, attempt + 1);
            void fetchArticlesRef.current({ preserveSelection: true });
            void fetchFeeds();
            return;
          }
          if (detail.contentRevision < mounted.contentRevision) return;
          if (mounted.clipFrozenAt != null && finalDetail.clipFrozenAt == null)
            finalDetail = { ...finalDetail, clipFrozenAt: mounted.clipFrozenAt };
          if (detail.contentRevision === mounted.contentRevision) {
            if (detail.contentMarkdown !== mounted.contentMarkdown) return;
          } else if (
            epoch !== interaction.current ||
            shouldDeferAutoContentSwap(opts?.explicit) ||
            (opts?.explicit
              ? opts.target !== detail.contentRevision
              : pendingContentUpgradeRef.current?.articleId === articleId)
          ) {
            recordPendingContentUpgrade(articleId, detail.contentRevision);
            return;
          }
        }
        if (missingEditor()) return recoverConflict();
        flushSync(() => {
          if (
            pendingContentUpgradeRef.current?.articleId === articleId &&
            pendingContentUpgradeRef.current.contentRevision <= detail.contentRevision
          ) {
            pendingContentUpgradeRef.current = null;
            setPendingFullTextArticleId(null);
          }
          setDetailError(null);
          setReaderState({ article: finalDetail, highlights: allHighlights });
          setArticles((prev) => syncContent(prev, finalDetail));
        });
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
    [recordKnownRevision, retainDrafts, shouldDeferAutoContentSwap, recordPendingContentUpgrade, handOff, invalidate, fetchFeeds]
  );

  useEffect(() => {
    loadArticleAndHighlightsRef.current = loadArticleAndHighlights;
  }, [loadArticleAndHighlights]);

  useEffect(() => {
    if (isSuspendedRef.current) return;
    if (selectedArticleId && readerStateRef.current?.article.id === selectedArticleId) return;
    void loadArticleAndHighlights(selectedArticleId);
  }, [selectedArticleId, nav, loadArticleAndHighlights]);
  const selectRow = (id: string) => {
    if (id === selectedArticleIdRef.current && readerStateRef.current?.article.id !== id) {
      session.current++;
      void loadArticleAndHighlights(id);
    } else setSelectedArticleId(id);
  };

  const refreshMetadata = useCallback(
    async (id: string) => {
      if (!platform.getMetadata) return;
      const version = articleDetailVersionRef.current.get(id);
      const original = readerStateRef.current?.article;
      const draft = highlightViewDraftRef.current?.highlight;
      const meta = await platform.getMetadata(id).catch(() => undefined);
      if (meta === undefined) return;
      const current = readerStateRef.current?.article;
      if (draft?.articleId === id && draft.trashGeneration !== meta?.trashGeneration)
        handOff(id, draft.trashGeneration);
      if (original?.id === id && original.trashGeneration !== meta?.trashGeneration) {
        invalidate(id, original.trashGeneration, !!meta);
        void fetchArticlesRef.current({ preserveSelection: true });
        void fetchFeeds();
        return;
      }
      if (!meta) return;
      const times = protect({ ...meta, id });
      const merge = <T extends ArticleSummary>(a: T): T =>
        a.id !== id || a.trashGeneration !== meta.trashGeneration
          ? a
          : {
              ...a,
              ...(version === articleDetailVersionRef.current.get(id) &&
              a.contentRevision === meta.contentRevision
                ? {
                    author: meta.author,
                    tags: meta.tags,
                    publishedAt: meta.publishedAt,
                    siteName: meta.siteName,
                  }
                : {}),
              clipFrozenAt: a.clipFrozenAt ?? times.clipFrozenAt,
              mediaPinnedAt: a.mediaPinnedAt ?? times.mediaPinnedAt,
            };
      setArticles((rows) => rows.map(merge));
      setReaderState((prev) =>
        prev?.article.id === id ? { ...prev, article: merge(prev.article) } : prev
      );
      if (current?.id === id && meta.contentRevision > current.contentRevision)
        recordPendingContentUpgrade(id, meta.contentRevision);
    },
    [handOff, invalidate, fetchFeeds, recordPendingContentUpgrade]
  );

  useEffect(() => {
    const focus = () => {
      const id = selectedArticleIdRef.current;
      const draft = highlightViewDraftRef.current?.highlight.articleId;
      if (id) void refreshMetadata(id);
      if (draft && draft !== id) void refreshMetadata(draft);
    };
    window.addEventListener("focus", focus);
    return () => window.removeEventListener("focus", focus);
  }, [refreshMetadata]);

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
      listen<ArticleEventPayload>(KUU_EVENTS.ARTICLE_METADATA_UPDATED, (e) => {
        const p = e.payload;
        if (!p?.articleId) return;
        if (p.trashGeneration != null) {
          const times = protect({
            id: p.articleId,
            trashGeneration: p.trashGeneration,
            clipFrozenAt: p.clipFrozenAt,
            mediaPinnedAt: p.mediaPinnedAt,
          });
          const merge = <T extends ArticleSummary>(x: T): T =>
            x.id === p.articleId && x.trashGeneration === p.trashGeneration
              ? {
                  ...x,
                  clipFrozenAt: x.clipFrozenAt ?? times.clipFrozenAt,
                  mediaPinnedAt: x.mediaPinnedAt ?? times.mediaPinnedAt,
                }
              : x;
          setReaderState((prev) => prev && { ...prev, article: merge(prev.article) });
          setArticles((rows) => rows.map(merge));
        }
        void refreshMetadata(p.articleId);
      })
    );
    register(
      listen(KUU_EVENTS.TRASH_CHANGED, () => {
        if (deleting.current) return;
        if (selectedArticleIdRef.current) void refreshMetadata(selectedArticleIdRef.current);
        const editing = highlightViewDraftRef.current?.highlight.articleId;
        if (editing && editing !== selectedArticleIdRef.current) void refreshMetadata(editing);
        void fetchFeeds();
        setHighlightsRefreshTick((t) => t + 1);
        void fetchArticlesRef.current({ preserveSelection: true });
      })
    );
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
          // A legacy duplicate event must never remount the current body.
          if (selectedArticleIdRef.current === clippedId) return;
          if (pendingContentUpgradeRef.current || shouldDeferAutoContentSwap()) {
            setDeferredClipNotice({ articleId: clippedId });
            return;
          }
          setDeferredClipNotice(null);
          setSelectedArticleId(clippedId);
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
        const epoch = interaction.current;
        const token = session.current;
        const mediaSeq = ++mediaFetchSeqRef.current;
        void platform
          .getArticleMedia(readyId)
          .then((media) => {
            if (
              disposed ||
              isSuspendedRef.current ||
              !media ||
              token !== session.current ||
              mediaSeq !== mediaFetchSeqRef.current ||
              selectedArticleIdRef.current !== readyId
            ) {
              return;
            }
            const mounted = readerStateRef.current;
            if (
              (event.payload.trashGeneration != null &&
                event.payload.trashGeneration !== media.trashGeneration) ||
              (mounted?.article.id === readyId &&
                mounted.article.trashGeneration !== media.trashGeneration)
            )
              return;
            recordKnownRevision(readyId, media.contentRevision);
            if (!mounted || mounted.article.id !== readyId) {
              pendingMediaRef.current = media;
              return;
            }
            if (media.contentRevision < mounted.article.contentRevision) return;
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
            } else if (
              epoch === interaction.current &&
              pendingContentUpgradeRef.current?.articleId !== readyId &&
              !shouldDeferAutoContentSwap()
            ) {
              pendingContentUpgradeRef.current = null;
              setPendingFullTextArticleId(null);
              void loadArticleAndHighlights(readyId, 0, { isAutoRefresh: true, epoch });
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
        const parent = readerStateRef.current?.article;
        if (
          parent?.id === updatedId &&
          event.payload.trashGeneration != null &&
          event.payload.trashGeneration !== parent.trashGeneration
        )
          return;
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
                if (!fresh || isSuspendedRef.current || selectedArticleIdRef.current === updatedId) return;
                const latestRev = latestKnownRevisionRef.current.get(updatedId) ?? 0;
                if (fresh.contentRevision < latestRev) return;
                recordKnownRevision(updatedId, fresh.contentRevision);
                articleListWriteSeqRef.current += 1;
                setArticles((prev) => syncContent(prev, fresh));
              })
              .catch(() => {});
          }
          return;
        }
        const mounted = readerStateRef.current;
        if (!mounted || mounted.article.id !== updatedId) return;
        if (newRevision <= mounted.article.contentRevision) return;

        if (pendingContentUpgradeRef.current?.articleId === updatedId || shouldDeferAutoContentSwap()) {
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
        if (selectedArticleIdRef.current) void refreshMetadata(selectedArticleIdRef.current);
        const edited = highlightViewDraftRef.current?.highlight.articleId;
        if (edited && edited !== selectedArticleIdRef.current) void refreshMetadata(edited);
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

  const handleUpdateArticle = async (patch: {
    status?: "inbox" | "library" | "archive";
    isStarred?: boolean;
    title?: string;
  }) => {
    const current = readerStateRef.current;
    if (!current || current.article.id !== selectedArticleIdRef.current) return;
    const targetId = current.article.id;
    const updateSeq = ++articleUpdateSeqRef.current;
    if (deleting.current === targetId) return;
    const response = await platform
      .updateArticle(targetId, patch, current.article.trashGeneration)
      .catch((error) => {
        setTrashNotice(trashError(error));
        if (!staleWrite(targetId, current.article.trashGeneration, error))
          void refreshMetadata(targetId);
        return null;
      });
    if (!response) return;
    const updated = protect(response);
    if (
      updated.trashGeneration !== current.article.trashGeneration ||
      readerStateRef.current?.article.trashGeneration !== updated.trashGeneration
    )
      return;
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
        if (
          !prev ||
          prev.article.id !== targetId ||
          prev.article.trashGeneration !== updated.trashGeneration
        )
          return prev;
        // Metadata updates (star/archive/library/title) NEVER silently swap out a newer pending contentRevision
        if (prev.article.contentRevision !== updated.contentRevision) {
          return {
            ...prev,
            article: {
              ...prev.article,
              clipFrozenAt: prev.article.clipFrozenAt ?? updated.clipFrozenAt,
              mediaPinnedAt: prev.article.mediaPinnedAt ?? updated.mediaPinnedAt,
              status: updated.status,
              isStarred: updated.isStarred,
              tags: updated.tags,
              scrollProgress: updated.scrollProgress,
              updatedAt: updated.updatedAt,
            },
          };
        }
        return {
          ...prev,
          article: {
            ...updated,
            clipFrozenAt: prev.article.clipFrozenAt ?? updated.clipFrozenAt,
            mediaPinnedAt: prev.article.mediaPinnedAt ?? updated.mediaPinnedAt,
          },
        };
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
    if (deleting.current) return;
    if (
      creating.current ||
      highlightCoordinator.getSavingIds().size ||
      highlightCoordinator.getDeletingIds().size
    ) {
      setTrashNotice("批注正在保存或删除，请稍后重试。");
      return;
    }
    const g = current.article.trashGeneration;
    const dirty = () =>
      Array.from(drafts.current.values()).filter(
        (d) => d.articleId === id && d.generation === g && d.text !== d.baseline
      );
    const pending = dirty().map((x) => ({ ...x }));
    if (pending.length > 1) {
      retainDrafts(id);
      setTrashNotice("有多份未保存的批注，请分别处理后再删除。");
      return;
    }
    deleting.current = id;
    const unlock = highlightCoordinator.guardArticle(id);
    let saved = false;
    try {
      const d = pending[0];
      const snapshot = JSON.stringify(pending);
      if (d) {
        const choice = await decide("这篇文章还有未保存的批注。", true);
        if (choice === "cancel" || snapshot !== JSON.stringify(dirty())) return;
        if (choice === "save") {
          await highlightCoordinator.updateHighlight({ id: d.id, note: d.text }, d.view, {
            draftRevisionAtSubmit: d.revision,
            generation: g,
            articleId: id,
            session: d.session,
            authorizedSave: true,
          });
          saved = true;
          if (dirty().length) throw new Error("TrashChanged");
        }
      }
      cancelPreview.current = false;
      setPreviewPending(true);
      const preview = await platform.deletePreview(id, g);
      setPreviewPending(false);
      if (cancelPreview.current) return;
      if ((await decide(deletionPrompt([preview], "move"))) !== "confirm") return;
      if (
        (saved ? dirty().length > 0 : snapshot !== JSON.stringify(dirty())) ||
        selectedArticleIdRef.current !== id
      )
        throw new Error("TrashChanged");
      setLockedArticle(id);
      const moved = await platform.deleteArticle(preview);
      handOff(id, g, saved ? undefined : d);
      if (
        readerStateRef.current?.article.id === id &&
        readerStateRef.current.article.trashGeneration !== g
      )
        return;
      setUndo(moved);
      setTrashNotice("");
      highlightCoordinator.notifyArticleDeleted(id, g);
      latestKnownRevisionRef.current.delete(id);
      bumpArticleDetailVersion(id);
      articleListWriteSeqRef.current++;
      if (selectedArticleIdRef.current === id) {
        detailSeqRef.current++;
        setReaderState(null);
        setSelectedArticleId(null);
      }
      setHighlightsRefreshTick((t) => t + 1);
      void fetchFeeds();
      void fetchArticlesRef.current({ cursor: null, offset: 0, append: false });
    } catch (e) {
      staleWrite(id, g, e);
      setTrashNotice(saved ? "批注已保存，文章未移入回收站。" : trashError(e));
      retainDrafts(id);
    } finally {
      setPreviewPending(false);
      setLockedArticle(null);
      unlock();
      deleting.current = null;
    }
  };

  const handleCreateHighlight = async (input: CreateHighlightInput): Promise<HighlightItem> => {
    const parent = readerStateRef.current?.article;
    if (!parent || parent.id !== input.articleId || deleting.current === input.articleId)
      throw new Error("文章状态已变化");
    creating.current++;
    interaction.current++;
    const created = await platform
      .createHighlight(input, parent.trashGeneration)
      .catch((e) => {
        staleWrite(input.articleId, parent.trashGeneration, e);
        throw e;
      })
      .finally(() => {
        creating.current--;
      });
    if (
      readerStateRef.current?.article.trashGeneration !== created.trashGeneration ||
      readerStateRef.current?.article.id !== input.articleId
    )
      return created;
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
    const a = readerState?.article;
    if (!a) throw new Error("文章状态已变化");
    interaction.current++;
    const draft = Array.from(drafts.current.values())
      .reverse()
      .find((x) => x.id === id && x.view === "reader" && x.generation === a.trashGeneration);
    await highlightCoordinator.updateHighlight({ id, ...patch }, "reader", {
      articleId: a.id,
      generation: a.trashGeneration,
      session: draft?.session,
      draftRevisionAtSubmit: draft?.revision,
    });
  };

  // Routes through the shared HighlightWriteCoordinator so ReaderView and HighlightsView
  // enforce one per-ID save/delete mutex and share deduplicated in-flight Promises.
  const handleDeleteHighlight = async (id: string, draft?: DeleteDraft): Promise<boolean> => {
    setHighlightWriteError(null);
    const targetArticleId =
      readerStateRef.current?.highlights.find((h) => h.id === id)?.articleId ??
      readerStateRef.current?.article.id ??
      null;
    const h = readerState?.highlights.find((x) => x.id === id);
    if (!h) return false;
    return highlightCoordinator.deleteHighlight(id, {
      generation: h.trashGeneration,
      articleId: targetArticleId,
      source: "reader",
      draft,
    });
  };

  const requestFullText = useCallback(
    async (id: string, rev: number, auto: boolean) => {
      const before = readerStateRef.current?.article;
      if (
        !before ||
        before.id !== id ||
        before.contentRevision !== rev ||
        before.clipFrozenAt != null
      )
        throw new Error("ArticleFrozen");
      const seq = ++fetchSeq.current,
        token = session.current,
        epoch = interaction.current;
      const result = await (
        auto
          ? platform.fetchArticleFullTextAuto(id, rev, before.trashGeneration)
          : platform.fetchArticleFullText(id, rev, before.trashGeneration)
      ).catch((e) => {
        if (!staleWrite(id, before.trashGeneration, e) && /ArticleFrozen/.test(String(e)))
          void refreshMetadata(id);
        throw e;
      });
      if (result.article.trashGeneration !== before.trashGeneration) {
        invalidate(id, before.trashGeneration, true);
        throw new Error("StaleGeneration");
      }
      const mounted = readerStateRef.current?.article;
      if (
        fetchSeq.current !== seq ||
        session.current !== token ||
        isSuspendedRef.current ||
        selectedArticleIdRef.current !== id ||
        mounted?.id !== id ||
        mounted.trashGeneration !== before.trashGeneration ||
        result.article.id !== id ||
        result.article.trashGeneration !== before.trashGeneration
      )
        return result;
      if (result.article.clipFrozenAt != null) void refreshMetadata(id);
      const target = Math.max(
        result.article.contentRevision,
        latestKnownRevisionRef.current.get(id) ?? 0
      );
      if (target > mounted.contentRevision) {
        recordKnownRevision(id, target);
        articleListWriteSeqRef.current++;
        if (
          epoch !== interaction.current ||
          shouldDeferAutoContentSwap() ||
          pendingContentUpgradeRef.current?.articleId === id
        )
          recordPendingContentUpgrade(id, target);
        else await loadArticleAndHighlights(id, 0, { epoch, isAutoRefresh: auto });
      }
      return result;
    },
    [
      loadArticleAndHighlights,
      shouldDeferAutoContentSwap,
      recordKnownRevision,
      recordPendingContentUpgrade,
      refreshMetadata,
    ]
  );
  const handleFetchFullText = useCallback(
    (id: string, rev: number) => requestFullText(id, rev, false),
    [requestFullText]
  );
  const handleFetchFullTextAuto = useCallback(
    (id: string, rev: number) => requestFullText(id, rev, true),
    [requestFullText]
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
          onSelect={(section) => {
            if (readerState) retainDrafts(readerState.article.id);
            setNav(section);
          }}
          ingestStatus={ingestStatus}
          onOpenQuickClip={() => setShowQuickClip(true)}
          onOpenSettings={() => setShowSettings(true)}
        />
      )}

      {nav === "trash" ? (
        <TrashView
          onChanged={() => {
            void fetchFeeds();
            setHighlightsRefreshTick((t) => t + 1);
          }}
        />
      ) : nav === "highlights" ? (
        <HighlightsView
          key={editorEpoch}
          lockedArticle={lockedArticle}
          refreshTick={highlightsRefreshTick}
          coordinator={highlightCoordinator}
          initialDraft={highlightViewDraft}
          onDraftChange={takeListDraft}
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
                section={nav}
                rssOnly={selectedFeedScope === "all_rss"}
                embedded
                items={visibleArticles}
                totalCount={totalArticles}
                selectedId={selectedArticleId}
                search={search}
                loading={loadingList}
                hasMore={hasMoreArticles}
                onSearchChange={setSearch}
                onSelect={selectRow}
                onLoadMore={() => {
                  if (search.trim()) {
                    if (nextOffset !== null) {
                      fetchArticles({ offset: nextOffset, append: true });
                    }
                  } else if (nextCursor !== null) {
                    fetchArticles({ cursor: nextCursor, append: true });
                  }
                }}
              />
            </div>
          ) : !focusMode ? (
            <ArticleList
              section={nav}
              items={visibleArticles}
              totalCount={totalArticles}
              selectedId={selectedArticleId}
              search={search}
              loading={loadingList}
              hasMore={hasMoreArticles}
              onSearchChange={setSearch}
              onSelect={selectRow}
              onLoadMore={() => {
                if (search.trim()) {
                  if (nextOffset !== null) {
                    fetchArticles({ offset: nextOffset, append: true });
                  }
                } else if (nextCursor !== null) {
                  fetchArticles({ cursor: nextCursor, append: true });
                }
              }}
            />
          ) : null}

          <ReaderView
            deletionPromptActive={!!decision || previewPending}
            editingLocked={lockedArticle != null && lockedArticle === readerState?.article.id}
            key={readerState?.article.trashGeneration}
            onReaderDraft={readerDraft}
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
                    void loadArticleAndHighlights(selectedArticleId, 0, {
                      explicit: true,
                      target: pendingContentUpgradeRef.current?.contentRevision,
                    });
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
            onScrollTopChange={rememberScroll}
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
          />
        </>
      )}

      {decision && (
        <div
          className="modal-backdrop"
          style={{ zIndex: 2100 }}
          role="dialog"
          aria-modal="true"
        >
          <div className="modal-card">
            <p>{decision.text}</p>
            <button
              className="btn"
              autoFocus
              onClick={() => {
                decision.resolve("cancel");
                setDecision(null);
              }}
            >
              取消
            </button>
            {decision.draft && (
              <button
                className="btn"
                onClick={() => {
                  decision.resolve("save");
                  setDecision(null);
                }}
              >
                保存后移入回收站
              </button>
            )}
            <button
              className="btn"
              onClick={() => {
                decision.resolve(decision.draft ? "discard" : "confirm");
                setDecision(null);
              }}
            >
              {decision.discard ? "确认放弃" : decision.draft ? "放弃并移入" : "移入回收站"}
            </button>
          </div>
        </div>
      )}
      {(trashNotice || undo || held.length > 0) && (
        <aside className="lifecycle-message" role="status">
          {trashNotice}
          {undo && (
            <>
              已移入回收站，24 小时内可还原。
              <button
                className="btn"
                onClick={async () => {
                  try {
                    await platform.restoreArticle(undo.id, undo.trashGeneration);
                    setUndo(null);
                    setSelectedArticleId(undo.id);
                    void fetchFeeds();
                    void fetchArticlesRef.current({ preserveSelection: true });
                  } catch (e) {
                    setTrashNotice(trashError(e));
                  }
                }}
              >
                撤销
              </button>
            </>
          )}
          {held.map((d) => (
            <label key={d.session}>
              {d.view === "reader" ? "阅读器" : "高亮列表"}未保存的批注（可复制）
              <textarea readOnly value={d.text} />
            </label>
          ))}
          <button
            className="btn"
            onClick={async () => {
              if (decision || deleting.current) return;
              if (
                held.length &&
                (await decide("确认已另存或放弃这些未保存的批注？", false, true)) !== "confirm"
              )
                return;
              for (const x of held) {
                if (drafts.current.get(x.session)?.revision === x.revision) {
                  drafts.current.delete(x.session);
                  if (
                    x.view === "highlights" &&
                    highlightViewDraftRef.current?.session === x.session
                  )
                    takeListDraft(null);
                }
              }
              setHeld((prev) =>
                prev.filter(
                  (x) =>
                    !held.some(
                      (d) =>
                        x.session === d.session && x.revision === d.revision && x.text === d.text
                    )
                )
              );
              setUndo(null);
              setTrashNotice("");
            }}
          >
            关闭
          </button>
        </aside>
      )}
      {settingsError && (
        <button className="btn" role="alert" style={{position: "fixed", bottom: 20, right: 20, zIndex: 999}}
          onClick={() => setSettingsError(false)}>阅读设置未能同步，已保留上次设置。关闭</button>
      )}
      {showSettings && (
        <SettingsModal
          ingestStatus={ingestStatus}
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
    </div>
  );
}
