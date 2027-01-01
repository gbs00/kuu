import { trimNote } from "../lib/articleDisplay";
import { useVirtualizer } from "@tanstack/react-virtual";
import { ArrowUpRight, Search, Trash2, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type { HighlightColor, HighlightItem } from "@kuu/shared";
import { platform } from "../adapters/platform";
import {
  createHighlightWriteCoordinator,
  type HighlightWriteCoordinator,
} from "../lib/highlightWriteCoordinator";

export interface HighlightDraftState {
  highlight: HighlightItem;
  session?: string;
  draftNote: string;
  revision: number;
}

type DraftUpdater =
  | HighlightDraftState
  | null
  | ((prev: HighlightDraftState | null) => HighlightDraftState | null);

interface HighlightsViewProps {
  lockedArticle?: string | null;
  onJumpToArticle: (articleId: string, paragraphIndex: number) => void;
  onHighlightDeleted?: (id: string, articleId: string) => void;
  onHighlightUpdated?: (item: HighlightItem) => void;
  coordinator?: HighlightWriteCoordinator;
  initialDraft?: HighlightDraftState | null;
  onDraftChange?: (draft: DraftUpdater) => void;
  externalError?: string | null;
  onDismissExternalError?: () => void;
  refreshTick: number;
}

const PAGE_SIZE = 200;

const COLOR_OPTIONS: Array<{ key: HighlightColor | "all"; label: string }> = [
  { key: "all", label: "全部" },
  { key: "amber", label: "暖黄" },
  { key: "sage", label: "竹绿" },
  { key: "sky", label: "霁蓝" },
  { key: "rose", label: "绯红" },
  { key: "lavender", label: "淡紫" },
];

export function HighlightsView({
  lockedArticle,
  onJumpToArticle,
  onHighlightDeleted,
  onHighlightUpdated,
  coordinator: externalCoordinator,
  initialDraft = null,
  onDraftChange,
  externalError = null,
  onDismissExternalError,
  refreshTick,
}: HighlightsViewProps) {
  const localCoordinatorRef = useRef<HighlightWriteCoordinator | null>(null);
  if (!externalCoordinator && !localCoordinatorRef.current) {
    localCoordinatorRef.current = createHighlightWriteCoordinator();
  }
  const coordinator = externalCoordinator ?? localCoordinatorRef.current!;

  const scrollRef = useRef<HTMLDivElement | null>(null);
  const editorTextareaRef = useRef<HTMLTextAreaElement | null>(null);
  const reqSeqRef = useRef(0);
  const queryEpochRef = useRef(0);
  const loadedQueryEpochRef = useRef(-1);
  const pendingSearchResyncRef = useRef(false);
  const isMountedRef = useRef(true);
  const initialLoadedRef = useRef(false);
  const loadingRef = useRef(false);
  const localSaveQueryEpochRef = useRef<Map<string, number>>(new Map());
  const localDeleteQueryEpochRef = useRef<Map<string, number>>(new Map());
  const busyNoticeHighlightIdRef = useRef<string | null>(null);
  const onDraftChangeRef = useRef(onDraftChange);
  const onDismissExternalErrorRef = useRef(onDismissExternalError);
  const fetchPageRef = useRef<(offset: number, append: boolean, retryDepth?: number) => Promise<void>>(
    async () => {}
  );
  const searchRef = useRef("");

  const [items, setItems] = useState<HighlightItem[]>([]);
  const [totalCount, setTotalCount] = useState(0);
  const [hasMore, setHasMore] = useState(false);
  const [loading, setLoading] = useState(false);
  const [search, setSearch] = useState("");
  const [color, setColor] = useState<HighlightColor | "all">("all");
  // Pinned non-virtualized active editor state so virtual scroll & filter/search refreshes
  // can NEVER unmount the active textarea or drop unsaved draft text.
  const [editingHighlight, setEditingHighlight] = useState<HighlightItem | null>(
    () => initialDraft?.highlight ?? null
  );
  const [pendingSwitchTarget, setPendingSwitchTarget] = useState<HighlightItem | null>(null);
  const [draftNote, setDraftNote] = useState<string>(() => initialDraft?.draftNote ?? "");
  // Shared per-highlight busy locks synced from HighlightWriteCoordinator (survives unmount/remount & ReaderView)
  const [savingIds, setSavingIds] = useState<ReadonlySet<string>>(() => coordinator.getSavingIds());
  const [deletingIds, setDeletingIds] = useState<ReadonlySet<string>>(() =>
    coordinator.getDeletingIds()
  );
  const [actionError, setActionError] = useState<string | null>(null);

  const itemsRef = useRef<HighlightItem[]>(items);
  const editingHighlightRef = useRef<HighlightItem | null>(editingHighlight);
  const pendingSwitchTargetRef = useRef<HighlightItem | null>(null);
  const draftNoteRef = useRef(draftNote);
  const draftSession = useRef(initialDraft?.session ?? crypto.randomUUID());
  const draftRevisionRef = useRef<number>(initialDraft?.revision ?? 0);
  const editingId = editingHighlight?.id ?? null;
  itemsRef.current = items;
  editingHighlightRef.current = editingHighlight;
  pendingSwitchTargetRef.current = pendingSwitchTarget;
  draftNoteRef.current = draftNote;
  onDraftChangeRef.current = onDraftChange;
  onDismissExternalErrorRef.current = onDismissExternalError;
  searchRef.current = search;

  const fetchPage = useCallback(
    async (offset: number, append: boolean, retryDepth = 0) => {
      const seq = ++reqSeqRef.current;
      const queryEpochAtStart = queryEpochRef.current;
      const writeAtStart = coordinator.getWriteEpoch();
      loadingRef.current = true;
      setLoading(true);
      try {
        const res = await platform.listHighlights({
          color,
          search: search.trim() || undefined,
          limit: PAGE_SIZE,
          offset,
        });
        if (
          !isMountedRef.current ||
          seq !== reqSeqRef.current ||
          queryEpochRef.current !== queryEpochAtStart
        ) {
          return;
        }

        // ANY highlight write committed while this list read was in flight (including cross-remount
        // or ReaderView mutations): discard stale snapshot and refetch unless deferred by active draft.
        if (coordinator.getWriteEpoch() !== writeAtStart) {
          if (!append && retryDepth < 2 && !pendingSearchResyncRef.current) {
            void fetchPage(0, false, retryDepth + 1);
          }
          return;
        }

        const nextItems = append ? [...itemsRef.current, ...res.items] : res.items;
        itemsRef.current = nextItems;
        loadedQueryEpochRef.current = queryEpochAtStart;
        setItems(nextItems);
        setTotalCount(res.totalCount);
        setHasMore(res.hasMore);
        initialLoadedRef.current = true;
      } catch (err) {
        console.error("[kuu] listHighlights failed:", err);
      } finally {
        if (isMountedRef.current && seq === reqSeqRef.current) {
          loadingRef.current = false;
          setLoading(false);
        }
      }
    },
    [color, search, coordinator]
  );

  useEffect(() => {
    fetchPageRef.current = fetchPage;
  }, [fetchPage]);

  // Unified subscriber handling BOTH same-instance and cross-remount highlight writes identically:
  // shared writeEpoch invalidation, immediate list sync, submittedNote draft reconciliation,
  // authoritative search/filter resync, and visible error reporting.
  useEffect(() => {
    isMountedRef.current = true;
    setSavingIds(coordinator.getSavingIds());
    setDeletingIds(coordinator.getDeletingIds());

    const unsubscribe = coordinator.subscribe((event) => {
      if (!isMountedRef.current) return;

      if (event.type === "state") {
        setSavingIds(event.savingIds);
        setDeletingIds(event.deletingIds);
        const noticeId = busyNoticeHighlightIdRef.current;
        if (noticeId && !event.savingIds.has(noticeId) && !event.deletingIds.has(noticeId)) {
          busyNoticeHighlightIdRef.current = null;
          setActionError(null);
        }
        return;
      }

      if (event.type === "error") {
        localSaveQueryEpochRef.current.delete(event.id);
        localDeleteQueryEpochRef.current.delete(event.id);
        if (/NotFound|StaleGeneration|ArticleUnavailable/.test(event.message))
          void fetchPageRef.current(0, false);
        // If parent App owns coordinator errors via externalError channel, don't duplicate into local actionError
        if (!onDismissExternalErrorRef.current) {
          busyNoticeHighlightIdRef.current = null;
          const prefix = event.op === "update" ? "保存批注失败：" : "删除高亮失败：";
          setActionError(`${prefix}${event.message}`);
        }
        return;
      }

      if (event.type === "updated") {
        const { id, item, submittedNote, draftRevisionAtSubmit, source } = event;
        const queryAtStart = localSaveQueryEpochRef.current.get(id);
        localSaveQueryEpochRef.current.delete(id);

        // Immediately sync committed highlight into loaded list BEFORE any async resync
        const syncedItems = itemsRef.current.map((h) =>
          h.id === id && h.trashGeneration === item.trashGeneration ? item : h
        );
        itemsRef.current = syncedItems;
        setItems(syncedItems);

        const isEditingThis =
          editingHighlightRef.current?.id === id &&
          editingHighlightRef.current.trashGeneration === item.trashGeneration;
        const hasActiveSearch = searchRef.current.trim().length > 0;
        const queryChanged = queryAtStart !== undefined && queryAtStart !== queryEpochRef.current;
        const isCrossMountOrExternal = queryAtStart === undefined;
        const needsResync = hasActiveSearch || queryChanged || isCrossMountOrExternal;

        if (isEditingThis) {
          if (submittedNote === undefined) {
            // Color-only mutation (e.g. from ReaderView): refresh metadata, preserve draft text & revision
            editingHighlightRef.current = item;
            setEditingHighlight(item);
            onDraftChangeRef.current?.((prev) =>
              prev && prev.highlight.id === id ? { ...prev, highlight: item } : prev
            );
          } else {
            const shouldCloseForHighlights =
              source === "highlights" &&
              event.session === draftSession.current &&
              draftNoteRef.current === submittedNote &&
              (draftRevisionAtSubmit === undefined ||
                draftRevisionRef.current === draftRevisionAtSubmit);

            if (shouldCloseForHighlights && item.note === trimNote(submittedNote)) {
              // Matches submitted revision/text cleanly (handles Rust .trim() consistently)
              editingHighlightRef.current = null;
              pendingSwitchTargetRef.current = null;
              setPendingSwitchTarget(null);
              setEditingHighlight(null);
              onDraftChangeRef.current?.((prev) => {
                if (!prev || prev.highlight.id !== id || prev.session !== event.session)
                  return prev;
                return prev.draftNote === submittedNote &&
                  (draftRevisionAtSubmit === undefined ||
                    prev.revision === draftRevisionAtSubmit)
                  ? null
                  : { ...prev, highlight: item };
              });
              if (needsResync || pendingSearchResyncRef.current) {
                pendingSearchResyncRef.current = false;
                void fetchPageRef.current(0, false);
              }
            } else {
              // User typed newer unsaved draft after save started (from HighlightsView or after ReaderView submit):
              // NEVER drop newer text — keep editor mounted and advance DB baseline to item.
              editingHighlightRef.current = item;
              setEditingHighlight(item);
              onDraftChangeRef.current?.((prev) =>
                prev && prev.highlight.id === id ? { ...prev, highlight: item } : prev
              );
              if (hasActiveSearch || queryChanged) {
                pendingSearchResyncRef.current = true;
              }
            }
          }
        } else if (
          (needsResync && !pendingSearchResyncRef.current) ||
          (pendingSearchResyncRef.current && !editingHighlightRef.current)
        ) {
          pendingSearchResyncRef.current = false;
          void fetchPageRef.current(0, false);
        }
        return;
      }

      if (event.type === "article-deleted") {
        const { articleId, generation } = event;
        const removed = (h?: HighlightItem | null) =>
          h?.articleId === articleId && h.trashGeneration === generation;
        if (removed(editingHighlightRef.current)) {
          editingHighlightRef.current = null;
          pendingSwitchTargetRef.current = null;
          pendingSearchResyncRef.current = false;
          setPendingSwitchTarget(null);
          setEditingHighlight(null);
          onDraftChangeRef.current?.((prev) => (removed(prev?.highlight) ? null : prev));
        } else if (removed(pendingSwitchTargetRef.current)) {
          pendingSwitchTargetRef.current = null;
          setPendingSwitchTarget(null);
        }
        if (itemsRef.current.some(removed)) {
          const pruned = itemsRef.current.filter((h) => !removed(h));
          itemsRef.current = pruned;
          setItems(pruned);
        }
        void fetchPageRef.current(0, false);
        return;
      }

      if (event.type === "deleted") {
        const { id, deleted } = event;
        if (
          editingHighlightRef.current?.id === id &&
          editingHighlightRef.current.trashGeneration !== event.generation
        )
          return;
        const queryAtStart = localDeleteQueryEpochRef.current.get(id);
        localDeleteQueryEpochRef.current.delete(id);

        let closedDeferredEditor = false;
        if (editingHighlightRef.current?.id === id) {
          editingHighlightRef.current = null;
          pendingSwitchTargetRef.current = null;
          setPendingSwitchTarget(null);
          setEditingHighlight(null);
          onDraftChangeRef.current?.((prev) => (prev?.highlight.id === id ? null : prev));
          if (pendingSearchResyncRef.current) {
            pendingSearchResyncRef.current = false;
            closedDeferredEditor = true;
          }
        } else if (pendingSwitchTargetRef.current?.id === id) {
          pendingSwitchTargetRef.current = null;
          setPendingSwitchTarget(null);
        }

        const hasActiveSearch = searchRef.current.trim().length > 0;
        const definitelyInCurrentFilter =
          !hasActiveSearch &&
          queryAtStart === queryEpochRef.current &&
          loadedQueryEpochRef.current === queryEpochRef.current &&
          itemsRef.current.some((h) => h.id === id);

        if (hasActiveSearch || closedDeferredEditor) {
          // Prune deleted row from loaded list immediately so user cannot reopen it before search resync returns;
          // authoritative list (including FTS->LIKE fallback) and totalCount come from DB re-query.
          if (itemsRef.current.some((h) => h.id === id)) {
            const pruned = itemsRef.current.filter((h) => h.id !== id);
            itemsRef.current = pruned;
            setItems(pruned);
          }
          void fetchPageRef.current(0, false);
        } else if (definitelyInCurrentFilter && deleted) {
          const nextItems = itemsRef.current.filter((h) => h.id !== id);
          itemsRef.current = nextItems;
          setItems(nextItems);
          setTotalCount((n) => Math.max(0, n - 1));
        } else if (deleted || definitelyInCurrentFilter) {
          if (itemsRef.current.some((h) => h.id === id)) {
            const pruned = itemsRef.current.filter((h) => h.id !== id);
            itemsRef.current = pruned;
            setItems(pruned);
          }
          void fetchPageRef.current(0, false);
        }
      }
    });

    return () => {
      isMountedRef.current = false;
      unsubscribe();
    };
  }, [coordinator]);

  useEffect(() => {
    // Synchronously invalidate in-flight requests and advance queryEpoch so old filter writes never decrement new filter counts
    reqSeqRef.current += 1;
    queryEpochRef.current += 1;
    pendingSearchResyncRef.current = false;
    initialLoadedRef.current = false;
    setHasMore(false);
    const timer = window.setTimeout(() => {
      fetchPage(0, false);
    }, search ? 120 : 0);
    return () => window.clearTimeout(timer);
  }, [fetchPage, refreshTick, search]);

  const getItemKey = useCallback((index: number) => items[index]?.id ?? index, [items]);

  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scrollRef.current,
    getItemKey,
    estimateSize: () => 148,
    overscan: 8,
  });

  const virtualItems = virtualizer.getVirtualItems();
  const lastIndex = virtualItems[virtualItems.length - 1]?.index ?? -1;

  useEffect(() => {
    if (
      initialLoadedRef.current &&
      hasMore &&
      !loading &&
      !loadingRef.current &&
      lastIndex >= items.length - 15 &&
      items.length > 0
    ) {
      fetchPage(items.length, true);
    }
  }, [hasMore, loading, lastIndex, items.length, fetchPage]);

  const activateEditor = (h: HighlightItem) => {
    if (lockedArticle === h.articleId) return;
    draftSession.current = crypto.randomUUID();
    const rev = coordinator.nextDraftRevision();
    editingHighlightRef.current = h;
    pendingSwitchTargetRef.current = null;
    draftNoteRef.current = h.note;
    draftRevisionRef.current = rev;
    setPendingSwitchTarget(null);
    setActionError(null);
    setEditingHighlight(h);
    setDraftNote(h.note);
    onDraftChangeRef.current?.({
      session: draftSession.current,
      highlight: h,
      draftNote: h.note,
      revision: rev,
    });
    if (pendingSearchResyncRef.current) {
      pendingSearchResyncRef.current = false;
      void fetchPageRef.current(0, false);
    }
    window.setTimeout(() => editorTextareaRef.current?.focus(), 0);
  };

  const openRowEditor = (h: HighlightItem) => {
    const current = editingHighlightRef.current;
    // Clicking the already-active card NEVER wipes unsaved draft or clears in-flight write locks
    if (current?.id === h.id) {
      editorTextareaRef.current?.focus();
      return;
    }
    if (coordinator.isSaving(h.id)) {
      busyNoticeHighlightIdRef.current = h.id;
      setActionError("该高亮正在保存批注，请稍候完成后再编辑。");
      return;
    }
    if (coordinator.isDeleting(h.id)) {
      busyNoticeHighlightIdRef.current = h.id;
      setActionError("该高亮正在删除中，无法编辑。");
      return;
    }
    if (current && coordinator.isDeleting(current.id) && draftNoteRef.current !== current.note) {
      editorTextareaRef.current?.focus();
      return;
    }
    if (current && coordinator.isSaving(current.id)) {
      busyNoticeHighlightIdRef.current = current.id;
      setActionError("当前批注正在保存，请稍候再切换到其他高亮。");
      editorTextareaRef.current?.focus();
      return;
    }
    if (current && draftNoteRef.current !== current.note) {
      pendingSwitchTargetRef.current = h;
      setPendingSwitchTarget(h);
      editorTextareaRef.current?.focus();
      return;
    }
    activateEditor(h);
  };

  const confirmSwitchTarget = () => {
    const current = editingHighlightRef.current;
    if (current && (current.articleId === lockedArticle || coordinator.isBusy(current.id)))
      return;
    const target = pendingSwitchTargetRef.current;
    if (!target) return;
    if (coordinator.isBusy(target.id)) {
      setActionError("目标高亮正在写入中，请稍候完成后再编辑。");
      return;
    }
    activateEditor(target);
  };

  // Closing the editor NEVER clears shared coordinator locks: per-ID write mutex persists until DB settles
  const closeRowEditor = (onlyIfId?: string) => {
    const current = editingHighlightRef.current;
    if (!current || current.articleId === lockedArticle || coordinator.isDeleting(current.id)) return;
    if (onlyIfId !== undefined && current.id !== onlyIfId) return;
    const closingId = current.id;
    editingHighlightRef.current = null;
    pendingSwitchTargetRef.current = null;
    setPendingSwitchTarget(null);
    setEditingHighlight(null);
    onDraftChangeRef.current?.((prev) => (prev?.highlight.id === closingId ? null : prev));
    if (pendingSearchResyncRef.current) {
      pendingSearchResyncRef.current = false;
      void fetchPageRef.current(0, false);
    }
  };

  const handleSaveNote = async (id: string) => {
    if (coordinator.isBusy(id)) return;
    const submittedNote = draftNoteRef.current;
    const submittedRevision = draftRevisionRef.current;
    const origin = editingHighlightRef.current;
    if (!origin || origin.id !== id) return;
    localSaveQueryEpochRef.current.set(id, queryEpochRef.current);
    pendingSwitchTargetRef.current = null;
    setPendingSwitchTarget(null);
    setActionError(null);
    onDismissExternalErrorRef.current?.();

    try {
      const updated = await coordinator.updateHighlight({ id, note: submittedNote }, "highlights", {
        session: draftSession.current,
        draftRevisionAtSubmit: submittedRevision,
        generation: origin.trashGeneration,
        articleId: origin.articleId,
      });
      onHighlightUpdated?.(updated);
    } catch {
      // Error surfaced uniformly via coordinator error event
    }
  };

  const handleDelete = async (id: string, articleId: string, generation: string) => {
    if (coordinator.isSaving(id)) {
      setActionError("该高亮正在保存批注，请稍候完成后再删除。");
      return;
    }
    localDeleteQueryEpochRef.current.set(id, queryEpochRef.current);
    setActionError(null);
    onDismissExternalErrorRef.current?.();

    try {
      const deleted = await coordinator.deleteHighlight(id, {
        articleId,
        generation,
        source: "highlights",
        draft: editingHighlightRef.current?.id === id
          ? { session: draftSession.current, revision: draftRevisionRef.current, text: draftNoteRef.current }
          : undefined,
      });
      if (deleted) {
        onHighlightDeleted?.(id, articleId);
      }
    } catch {
      // Error surfaced uniformly via coordinator error event
    }
  };

  // Persistence errors from coordinator ALWAYS take priority over temporary local notices;
  // dismissing clears ONLY the message the user is actually looking at.
  const showingExternalError = Boolean(externalError);
  const visibleError = externalError || actionError;
  const activeInFlightSave = editingHighlight
    ? coordinator.getInFlightSave(editingHighlight.id)
    : undefined;
  const isLockedByExternalSave =
    Boolean(editingHighlight && savingIds.has(editingHighlight.id)) &&
    activeInFlightSave?.source === "reader";

  return (
    <section className="highlights-view">
      <header className="highlights-header" data-tauri-drag-region>
        <div data-tauri-drag-region>
          <h2 style={{ margin: 0, fontSize: 18, fontWeight: 600, pointerEvents: "none" }}>
            高亮与批注
          </h2>
          <div
            style={{
              fontSize: 12,
              color: "var(--ink-muted)",
              marginTop: 2,
              pointerEvents: "none",
            }}
          >
            共 {totalCount.toLocaleString()} 条高亮
          </div>
        </div>

        <div style={{ flex: 1, alignSelf: "stretch", minWidth: 24 }} data-tauri-drag-region />

        <div className="search-box" style={{ width: 260 }}>
          <Search size={14} style={{ color: "var(--ink-muted)" }} />
          <input
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="搜索高亮或批注"
          />
          {search && (
            <button
              className="icon-btn"
              style={{ height: 20, padding: "0 4px" }}
              onClick={() => setSearch("")}
            >
              <X size={13} />
            </button>
          )}
        </div>

        <div style={{ display: "flex", gap: 4 }}>
          {COLOR_OPTIONS.map((opt) => (
            <button
              key={opt.key}
              className={`btn ${color === opt.key ? "primary" : ""}`}
              style={{ padding: "5px 10px", fontSize: 12 }}
              onClick={() => setColor(opt.key)}
            >
              {opt.label}
            </button>
          ))}
        </div>
      </header>

      {visibleError && (
        <div
          style={{
            padding: "8px 28px",
            background: "rgba(185, 28, 28, 0.08)",
            color: "#b91c1c",
            fontSize: 12.5,
            display: "flex",
            justifyContent: "space-between",
            alignItems: "center",
            borderBottom: "1px solid var(--border-subtle)",
          }}
        >
          <span>{visibleError}</span>
          <button
            className="icon-btn"
            onClick={() => {
              if (showingExternalError) {
                onDismissExternalErrorRef.current?.();
              } else {
                setActionError(null);
              }
            }}
          >
            <X size={13} />
          </button>
        </div>
      )}

      {editingHighlight && (
        <div
          data-pinned-highlight-editor={editingHighlight.id}
          style={{
            flexShrink: 0,
            maxHeight: "46vh",
            overflowY: "auto",
            padding: "14px 28px 12px",
            borderBottom: "1px solid var(--border-subtle)",
            background: "var(--surface)",
          }}
        >
          <div style={{ maxWidth: 820, margin: "0 auto" }}>
            <article
              className={`highlight-card color-${editingHighlight.color}`}
              style={{ marginBottom: 0, boxShadow: "0 4px 18px rgba(0, 0, 0, 0.06)" }}
            >
              <div
                style={{
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "space-between",
                  marginBottom: 6,
                  fontSize: 12,
                  color: "var(--ink-muted)",
                }}
              >
                <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
                  <strong style={{ color: "var(--ink)", fontWeight: 600 }}>正在编辑批注</strong>
                  <button
                    className="icon-btn"
                    style={{ padding: "0 6px", fontSize: 12 }}
                    onClick={() =>
                      onJumpToArticle(editingHighlight.articleId, editingHighlight.paragraphIndex)
                    }
                    title="跳转查看原文（当前未保存草稿将自动暂存）"
                  >
                    <span>{editingHighlight.articleDisplayTitle || "查看原文"}</span>
                    <ArrowUpRight size={13} />
                  </button>
                </div>
                <button
                  className="icon-btn"
                  onClick={() => closeRowEditor()}
                  title="关闭编辑器"
                >
                  <X size={14} />
                </button>
              </div>

              <div
                style={{
                  fontSize: 13.5,
                  lineHeight: 1.6,
                  color: "var(--ink)",
                  marginBottom: 8,
                  maxHeight: 96,
                  overflowY: "auto",
                  paddingRight: 4,
                }}
              >
                “{editingHighlight.quote}”
              </div>

              {isLockedByExternalSave && (
                <div
                  style={{
                    marginBottom: 8,
                    padding: "6px 10px",
                    borderRadius: 6,
                    background: "rgba(180, 83, 9, 0.08)",
                    color: "var(--ink-secondary)",
                    fontSize: 12,
                  }}
                >
                  阅读器正在保存此高亮的批注，保存完成后将自动同步（暂为只读）。
                </div>
              )}

              <textarea
                ref={editorTextareaRef}
                aria-label="批注内容"
                className="text-area"
                rows={3}
                readOnly={isLockedByExternalSave || deletingIds.has(editingHighlight.id) || lockedArticle === editingHighlight.articleId}
                placeholder="记录你的思考、问题或双链线索..."
                value={draftNote}
                onChange={(e) => {
                  const activeId = editingHighlightRef.current?.id;
                  if (activeId && coordinator.getInFlightSave(activeId)?.source === "reader") {
                    return;
                  }
                  const nextVal = e.target.value;
                  const nextRev = coordinator.nextDraftRevision();
                  draftNoteRef.current = nextVal;
                  draftRevisionRef.current = nextRev;
                  if (pendingSwitchTargetRef.current) {
                    pendingSwitchTargetRef.current = null;
                    setPendingSwitchTarget(null);
                  }
                  setDraftNote(nextVal);
                  if (editingHighlightRef.current) {
                    onDraftChangeRef.current?.({
                      highlight: editingHighlightRef.current,
                      session: draftSession.current,
                      draftNote: nextVal,
                      revision: nextRev,
                    });
                  }
                }}
                autoFocus
              />

              {pendingSwitchTarget && (
                <div
                  style={{
                    marginTop: 8,
                    padding: "8px 10px",
                    borderRadius: 6,
                    background: "rgba(180, 83, 9, 0.08)",
                    color: "var(--ink)",
                    fontSize: 12,
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "space-between",
                    gap: 10,
                  }}
                >
                  <span>
                    当前草稿尚未保存，是否放弃修改并切换到「
                    {pendingSwitchTarget.quote.slice(0, 24)}」？
                  </span>
                  <div style={{ display: "flex", gap: 6, flexShrink: 0 }}>
                    <button
                      className="btn"
                      style={{ padding: "3px 8px", fontSize: 12 }}
                      onClick={() => {
                        pendingSwitchTargetRef.current = null;
                        setPendingSwitchTarget(null);
                        editorTextareaRef.current?.focus();
                      }}
                    >
                      继续编辑
                    </button>
                    <button
                      className="btn primary"
                      style={{ padding: "3px 8px", fontSize: 12 }}
                      onClick={confirmSwitchTarget}
                    >
                      放弃并切换
                    </button>
                  </div>
                </div>
              )}

              <div
                style={{
                  display: "flex",
                  alignItems: "center",
                  justifyContent: "space-between",
                  marginTop: 8,
                }}
              >
                <button
                  className="icon-btn danger"
                  disabled={
                    deletingIds.has(editingHighlight.id) || savingIds.has(editingHighlight.id)
                  }
                  onClick={() =>
                    handleDelete(
                      editingHighlight.id,
                      editingHighlight.articleId,
                      editingHighlight.trashGeneration
                    )
                  }
                  title="删除当前高亮"
                >
                  <Trash2 size={13} />
                  <span>{deletingIds.has(editingHighlight.id) ? "删除中..." : "删除高亮"}</span>
                </button>
                <div style={{ display: "flex", gap: 6 }}>
                  <button className="btn" onClick={() => closeRowEditor()}>
                    取消
                  </button>
                  <button
                    className="btn primary"
                    disabled={
                      savingIds.has(editingHighlight.id) || deletingIds.has(editingHighlight.id)
                    }
                    onClick={() => handleSaveNote(editingHighlight.id)}
                  >
                    {savingIds.has(editingHighlight.id) ? "保存中..." : "保存批注"}
                  </button>
                </div>
              </div>
            </article>
          </div>
        </div>
      )}

      <div ref={scrollRef} style={{ flex: 1, overflowY: "auto", padding: "18px 28px 60px" }}>
        {items.length === 0 && !loading ? (
          <div className="empty-state">
            <div>{search.trim() || color !== "all" ? "没有找到匹配的高亮" : "还没有高亮"}</div>
            <div style={{ fontSize: 12 }}>{search.trim() || color !== "all" ? "试试其他关键词或颜色。" : "在正文里选中文字，就能高亮或写批注。"}</div>
          </div>
        ) : (
          <div
            style={{
              height: `${virtualizer.getTotalSize()}px`,
              maxWidth: 820,
              margin: "0 auto",
              position: "relative",
            }}
          >
            {virtualItems.map((vRow) => {
              const h = items[vRow.index];
              if (!h) return null;
              const isEditingRow = editingId === h.id;
              return (
                <div
                  key={h.id}
                  data-index={vRow.index}
                  ref={virtualizer.measureElement}
                  style={{
                    position: "absolute",
                    top: 0,
                    left: 0,
                    width: "100%",
                    transform: `translateY(${vRow.start}px)`,
                  }}
                >
                  <article
                    className={`highlight-card color-${h.color}`}
                    style={isEditingRow ? { boxShadow: "0 0 0 1.5px var(--accent)" } : undefined}
                  >
                    <div
                      style={{
                        fontSize: 14.5,
                        lineHeight: 1.7,
                        color: "var(--ink)",
                        marginBottom: 8,
                      }}
                    >
                      “{h.quote}”
                    </div>

                    {h.note ? (
                      <div
                        style={{
                          padding: "8px 10px",
                          borderRadius: 6,
                          background: "var(--bg)",
                          fontSize: 13,
                          lineHeight: 1.55,
                          color: "var(--ink-secondary)",
                          marginBottom: 10,
                          cursor: isEditingRow ? "default" : "pointer",
                        }}
                        onClick={() => openRowEditor(h)}
                        title={isEditingRow ? "正在上方编辑该批注" : "点击编辑批注"}
                      >
                        {h.note}
                      </div>
                    ) : null}

                    <div
                      style={{
                        display: "flex",
                        alignItems: "center",
                        justifyContent: "space-between",
                        fontSize: 12,
                        color: "var(--ink-muted)",
                      }}
                    >
                      <button
                        className="icon-btn"
                        style={{ padding: "0 6px", fontSize: 12 }}
                        onClick={() => onJumpToArticle(h.articleId, h.paragraphIndex)}
                      >
                        <span>{h.articleDisplayTitle || "查看原文"}</span>
                        <ArrowUpRight size={13} />
                      </button>

                      <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
                        <button
                          className="icon-btn"
                          disabled={isEditingRow || savingIds.has(h.id) || deletingIds.has(h.id)}
                          onClick={() => openRowEditor(h)}
                        >
                          {savingIds.has(h.id)
                            ? "保存中..."
                            : isEditingRow
                              ? "编辑中"
                              : h.note
                                ? "编辑批注"
                                : "添加批注"}
                        </button>
                        <button
                          className="icon-btn danger"
                          disabled={deletingIds.has(h.id) || savingIds.has(h.id)}
                          onClick={() => handleDelete(h.id, h.articleId, h.trashGeneration)}
                          title="删除高亮"
                        >
                          <Trash2 size={13} />
                          <span>{deletingIds.has(h.id) ? "删除中..." : "删除"}</span>
                        </button>
                      </div>
                    </div>
                  </article>
                </div>
              );
            })}
          </div>
        )}
      </div>
    </section>
  );
}
