import type { DeleteDraft } from "../lib/highlightWriteCoordinator";
import { trimNote } from "../lib/articleDisplay";
import { ArtifactAction } from "./ArtifactAction";
import { articleDates, publicSource, markdownQuote } from "../lib/articleDisplay";
import {
  Archive,
  BookOpen,
  Copy,
  ExternalLink,
  FileText,
  ListTree,
  Loader2,
  Maximize2,
  MessageSquarePlus,
  Minimize2,
  Star,
  Trash2,
  Type,
  X,
} from "lucide-react";
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type {
  ArticleDetail,
  CreateHighlightInput,
  FullTextFetchResult,
  HighlightColor,
  HighlightItem,
  ReaderFontFamily,
  ReaderSettings,
  ReaderTheme,
} from "@kuu/shared";
import {
  applyCssHighlights,
  captureSelectionAnchor,
  clearCssHighlights,
  computeMarginNotePositions,
  findOverlappingHighlights,
  getHighlightAnchorRect,
  hitTestHighlightAtPoint,
  updateActiveHighlightLayer,
  type MarginNotePosition,
  type ParagraphHighlightIndex,
  type ResolvedHighlight,
  type SelectionAnchor,
} from "../lib/highlightEngine";
import { platform, stripMarkdownToVisibleText } from "../adapters/platform";
import { isSafeKuuMediaUrl, renderArticleMarkdown } from "../lib/markdownRenderer";

export interface ReaderBenchmarkBridge {
  getScrollElement: () => HTMLDivElement | null;
  getProseElement: () => HTMLDivElement | null;
  getHighlightIndex: () => ParagraphHighlightIndex;
  getResolvedHighlights: () => ResolvedHighlight[];
  getCurrentArticleId: () => string | null;
}

export interface JumpTarget {
  articleId: string;
  paragraphIndex: number;
}

interface ClickedHighlightToolbar {
  highlightId: string;
  rect: { left: number; top: number; width: number; height: number };
}

interface MarginNoteCardProps {
  highlight: HighlightItem;
  top: number;
  active: boolean;
  deleting: boolean;
  onMeasure: (id: string, height: number) => void;
  onOpenEditor: (h: HighlightItem) => void;
  onDelete: (id: string) => void;
}

/**
 * Memoized margin note card with ResizeObserver-backed height reporting:
 * never triggers O(N) synchronous getBoundingClientRect() on popover-close / scroll re-renders.
 */
const MarginNoteCard = memo(function MarginNoteCard({
  highlight,
  top,
  active,
  deleting,
  onMeasure,
  onOpenEditor,
  onDelete,
}: MarginNoteCardProps) {
  const cardRef = useRef<HTMLDivElement | null>(null);

  useLayoutEffect(() => {
    const el = cardRef.current;
    if (!el) return;
    onMeasure(highlight.id, el.getBoundingClientRect().height);

    const ro = new ResizeObserver((entries) => {
      const entry = entries[0];
      if (!entry) return;
      const h =
        entry.borderBoxSize?.[0]?.blockSize ??
        entry.target.getBoundingClientRect().height;
      onMeasure(highlight.id, h);
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [highlight.id, highlight.note, highlight.quote, onMeasure]);

  return (
    <div
      ref={cardRef}
      className={`margin-card color-${highlight.color} ${active ? "active" : ""}`}
      style={{ top: `${top}px` }}
      onClick={() => onOpenEditor(highlight)}
    >
      <div className="margin-card-head">
        <div className="margin-card-quote">“{highlight.quote}”</div>
        <button
          className="margin-card-del"
          title="删除高亮与批注"
          disabled={deleting}
          onClick={(e) => {
            e.stopPropagation();
            onDelete(highlight.id);
          }}
        >
          <Trash2 size={12} />
        </button>
      </div>
      <div className="margin-card-note">{highlight.note}</div>
    </div>
  );
});

interface SelectionSnapshot {
  anchor: SelectionAnchor;
  articleId: string;
  contentVersion: number;
}

interface ReaderViewProps {
  article: ArticleDetail | null;
  highlights: HighlightItem[];
  savingHighlightIds?: ReadonlySet<string>;
  deletingHighlightIds?: ReadonlySet<string>;
  externalError?: string | null;
  onDismissExternalError?: () => void;
  loadError?: string | null;
  deferredClipArticleId?: string | null;
  onOpenDeferredClip?: (articleId: string) => void;
  onDismissDeferredClip?: () => void;
  onReaderDraft?: (
    session: string,
    id: string,
    text: string | null,
    baseline: string,
    revision: number
  ) => void;
  editingLocked?: boolean;
  deletionPromptActive?: boolean;
  onEditingDraftChange?: (editing: boolean) => void;
  onReadingInteractionChange?: (busy: boolean) => void;
  pendingFullTextReady?: boolean;
  onApplyPendingFullText?: () => void;
  onDismissPendingFullText?: () => void;
  onRetryLoad?: () => void;
  onSyncLatestArticle?: () => void;
  settings: ReaderSettings;
  focusMode: boolean;
  jumpTarget: JumpTarget | null;
  restoreScrollTop: number | null;
  onConsumeRestoreScroll: () => void;
  onScrollTopChange?: (scrollTop: number) => void;
  onClearJump: () => void;
  onToggleFocus: () => void;
  onUpdateSettings: (patch: Partial<ReaderSettings>) => void;
  onUpdateArticle: (patch: {
    status?: "inbox" | "library" | "archive";
    isStarred?: boolean;
    title?: string;
  }) => Promise<void>;
  onDeleteArticle: () => Promise<void>;
  onCreateHighlight: (input: CreateHighlightInput) => Promise<HighlightItem>;
  onUpdateHighlight: (id: string, patch: { color?: HighlightColor; note?: string }) => Promise<void>;
  onDeleteHighlight: (id: string, draft?: DeleteDraft) => Promise<boolean>;
  onFetchFullText?: (
    articleId: string,
    expectedContentRevision: number
  ) => Promise<FullTextFetchResult>;
  onFetchFullTextAuto?: (
    articleId: string,
    expectedContentRevision: number
  ) => Promise<FullTextFetchResult>;
  onOpenExternalUrl?: (url: string) => Promise<void>;
  benchmarkBridgeRef?: React.MutableRefObject<ReaderBenchmarkBridge | null>;
}

const COLORS: HighlightColor[] = ["amber", "sage", "sky", "rose", "lavender"];

function isSafeHttpExternalUrl(raw: string): boolean {
  const trimmed = raw.trim();
  return /^https?:\/\//i.test(trimmed) && publicSource(trimmed) !== null;
}

/**
 * Heuristic detecting RSS articles whose feed only shipped a short excerpt or title-only stub
 * (rev 1, valid http/https originalUrl), eligible for silent one-shot full-text upgrade on open
 * ONLY when the subscribed feed has enabled `fetch_full_text`.
 */
export function isLikelySummaryOnlyRssArticle(article: ArticleDetail): boolean {
  if (article.clipFrozenAt != null || article.sourceType !== "rss" || article.contentRevision !== 1)
    return false;
  if (!isSafeHttpExternalUrl(article.originalUrl)) {
    return false;
  }
  const trimmed = article.contentMarkdown.trim();
  if (!trimmed) return true;
  const visible = stripMarkdownToVisibleText(trimmed).trim();
  if (visible.length < 480 || article.wordCount < 180) return true;
  return /(?:\.\.\.|…|\[\.\.\.\]|\[…\]|read more|continue reading|继续阅读|阅读全文)\s*$/i.test(
    visible
  );
}

function isContentRevisionConflictError(msg: string): boolean {
  const lower = msg.toLowerCase();
  return (
    msg.includes("正文已更新") ||
    msg.includes("正文版本") ||
    msg.includes("版本冲突") ||
    lower.includes("content_revision") ||
    lower.includes("contentrevision")
  );
}

// Copying a private note requires exact DOM boundaries. Do not reuse the
// selection toolbar's anchor recovery, which can substitute or clamp an end.
function quoteBounds(prose: Element, range: Range) {
  function endpoint(container: Node, offset: number, side: "start" | "end") {
    // An element offset lies between children. Inspect the child on the
    // selected side of the boundary, never the adjacent unselected block.
    const node = container instanceof Text
      ? container
      : container.childNodes[side === "start" ? offset : offset - 1];
    if (!(node instanceof Text || node instanceof Element)) return;
    const element = node instanceof Text ? node.parentElement : node;
    const block = element?.closest("[data-p-idx]");
    if (!block || !prose.contains(block)) return;
    const index = block.getAttribute("data-p-idx");
    if (!index || !/^\d+$/.test(index)) return;

    const prefix = prose.ownerDocument.createRange();
    prefix.selectNodeContents(block);
    if (node === container) prefix.setEnd(node, offset);
    else if (side === "start") prefix.setEnd(node, 0);
    else prefix.setEnd(node, node instanceof Text ? node.length : node.childNodes.length);
    return { index: Number(index), offset: prefix.toString().length };
  }

  const start = endpoint(range.startContainer, range.startOffset, "start");
  const end = endpoint(range.endContainer, range.endOffset, "end");
  if (!start || !end) return;
  return {
    paragraphIndex: start.index, startOffset: start.offset,
    endParagraphIndex: end.index, endOffset: end.offset,
  };
}

export function ReaderView({
  article,
  highlights,
  savingHighlightIds,
  deletingHighlightIds,
  externalError,
  onDismissExternalError,
  loadError,
  deferredClipArticleId,
  onOpenDeferredClip,
  onDismissDeferredClip,
  onReaderDraft,
  editingLocked,
  deletionPromptActive,
  onEditingDraftChange,
  onReadingInteractionChange,
  pendingFullTextReady = false,
  onApplyPendingFullText,
  onDismissPendingFullText,
  onRetryLoad,
  onSyncLatestArticle,
  settings,
  focusMode,
  jumpTarget,
  restoreScrollTop,
  onConsumeRestoreScroll,
  onScrollTopChange,
  onClearJump,
  onToggleFocus,
  onUpdateSettings,
  onUpdateArticle,
  onDeleteArticle,
  onCreateHighlight,
  onUpdateHighlight,
  onDeleteHighlight,
  onFetchFullText,
  onFetchFullTextAuto,
  onOpenExternalUrl,
  benchmarkBridgeRef,
}: ReaderViewProps) {
  const scrollContainerRef = useRef<HTMLDivElement | null>(null);
  const proseRef = useRef<HTMLDivElement | null>(null);
  const marginRailRef = useRef<HTMLElement | null>(null);
  const [dimmed, setDimmed] = useState(false);
  const [narrow, setNarrow] = useState(() => window.matchMedia?.("(max-width: 1180px)").matches ?? false);
  useEffect(() => {
    const media = window.matchMedia?.("(max-width: 1180px)");
    if (!media) return;
    const update = () => setNarrow(media.matches);
    update();
    media.addEventListener("change", update);
    return () => media.removeEventListener("change", update);
  }, []);
  const resolvedRef = useRef<ResolvedHighlight[]>([]);
  const indexRef = useRef<ParagraphHighlightIndex>(new Map());
  const cardHeightMapRef = useRef<Map<string, number>>(new Map());
  const layoutRafRef = useRef<number | null>(null);
  const hasPopoverRef = useRef(false);
  const currentArticleIdRef = useRef<string | null>(null);
  const draftSession = useRef("");
  const draftBaseline = useRef("");
  const editLock = useRef(editingLocked);
  editLock.current = editingLocked;
  const draftHandler = useRef(onReaderDraft);
  draftHandler.current = onReaderDraft;
  const articleKey = article ? article.trashGeneration + ":" + article.id : "";
  const keyRef = useRef(articleKey);
  keyRef.current = articleKey;
  const editingNoteIdRef = useRef<string | null>(null);
  const onEditingDraftChangeRef = useRef(onEditingDraftChange);
  const onReadingInteractionChangeRef = useRef(onReadingInteractionChange);
  const savingHighlightIdsRef = useRef(savingHighlightIds);
  const deletingHighlightIdsRef = useRef(deletingHighlightIds);
  const busyNoticeHighlightIdRef = useRef<string | null>(null);
  const contentVersionRef = useRef(0);
  const selectionSeqRef = useRef(0);
  const editSessionSeqRef = useRef(0);
  const saveReqSeqRef = useRef(0);
  const draftRevisionRef = useRef(0);
  const autoFullTextAttemptedRef = useRef<Set<string>>(new Set());
  const inFlightFullTextIdsRef = useRef<Set<string>>(new Set());
  const creatingHighlightRef = useRef(false);
  const pointerSelectingRef = useRef(false);
  const tocButtonRef = useRef<HTMLButtonElement | null>(null);
  const tocDrawerRef = useRef<HTMLElement | null>(null);

  const [moreOpen, setMoreOpen] = useState(false);
  const [showTypo, setShowTypo] = useState(false);
  const [showToc, setShowToc] = useState(false);
  const [selectionSnapshot, setSelectionSnapshot] = useState<SelectionSnapshot | null>(null);
  const [clickedToolbar, setClickedToolbar] = useState<ClickedHighlightToolbar | null>(null);
  const [editingNoteId, setEditingNoteId] = useState<string | null>(null);
  // Only an open editor or toolbar owns the temporary overlay and active margin card.
  const activeHighlightId = editingNoteId ?? clickedToolbar?.highlightId ?? null;
  const [draftNoteText, setDraftNoteText] = useState("");
  const [savingNote, setSavingNote] = useState(false);
  const [marginPositions, setMarginPositions] = useState<MarginNotePosition[]>([]);
  const [lightboxSrc, setLightboxSrc] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [needsContentSync, setNeedsContentSync] = useState(false);
  const [fetchingFullText, setFetchingFullText] = useState(false);
  const [fullTextNotice, setFullTextNotice] = useState<string | null>(null);
  const [resolvedIndexVersion, setResolvedIndexVersion] = useState(0);
  const [deletingIds, setDeletingIds] = useState<Set<string>>(() => new Set());
  const [creatingHighlight, setCreatingHighlight] = useState(false);

  const selectionAnchor = selectionSnapshot?.anchor ?? null;
  hasPopoverRef.current = Boolean(selectionSnapshot || clickedToolbar);
  currentArticleIdRef.current = article?.id ?? null;
  editingNoteIdRef.current = editingNoteId;
  onEditingDraftChangeRef.current = onEditingDraftChange;
  onReadingInteractionChangeRef.current = onReadingInteractionChange;
  savingHighlightIdsRef.current = savingHighlightIds;
  deletingHighlightIdsRef.current = deletingHighlightIds;

  // Defense-in-depth: strictly scope highlights to the currently mounted article
  const ownHighlights = useMemo(
    () => (article ? highlights.filter((h) => h.articleId === article.id) : []),
    [article?.id, highlights]
  );

  // Keep leading duplicate H1 visible if an existing highlight is anchored on paragraph 0
  const hasTitleHighlight = useMemo(
    () => ownHighlights.some((h) => h.paragraphIndex === 0),
    [ownHighlights]
  );

  // Keep the committed HTML while a native selection touches the prose. A
  // newer media map replaces the pending one, never the selected text nodes.
  const media = useMemo(() => ({
    id: article?.id, revision: article?.contentRevision, map: article?.mediaMap,
  }), [article?.id, article?.contentRevision, article?.mediaMap]);
  const [shownMedia, setShownMedia] = useState(media);
  const sameBody = media.id === shownMedia.id && media.revision === shownMedia.revision;
  const mediaMap = sameBody ? shownMedia.map : media.map;
  useLayoutEffect(() => {
    if (shownMedia === media) return;
    const flush = () => {
      const prose = proseRef.current;
      const selection = window.getSelection();
      if (sameBody && prose && selection && !selection.isCollapsed &&
          (prose.contains(selection.anchorNode) || prose.contains(selection.focusNode))) return;
      setShownMedia(media);
    };
    document.addEventListener("selectionchange", flush);
    flush();
    return () => document.removeEventListener("selectionchange", flush);
  }, [media, shownMedia, sameBody]);

  const rendered = useMemo(() => {
    if (!article || !mediaMap) return null;
    return renderArticleMarkdown(article.contentMarkdown, mediaMap, article.title, hasTitleHighlight);
  }, [article?.id, article?.title, article?.contentMarkdown, mediaMap, hasTitleHighlight]);
  const proseHtml = useMemo(() => ({ __html: rendered?.html ?? "" }), [rendered]);

  // Close TOC popover when switching articles or when current article has no headings
  useEffect(() => {
    setShowToc(false);
  }, [article?.id]);

  useEffect(() => {
    if (!showToc) return;
    const handlePointerDown = (e: MouseEvent) => {
      const target = e.target as Node | null;
      if (!target) return;
      if (tocDrawerRef.current?.contains(target) || tocButtonRef.current?.contains(target)) {
        return;
      }
      setShowToc(false);
    };
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setShowToc(false);
      }
    };
    document.addEventListener("mousedown", handlePointerDown);
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("mousedown", handlePointerDown);
      document.removeEventListener("keydown", handleKeyDown);
    };
  }, [showToc]);

  const clearProseSelection = useCallback(() => {
    // Invalidate pending selection actions even if focus has already moved to an input.
    selectionSeqRef.current += 1;
    setSelectionSnapshot(null);
    const prose = proseRef.current;
    const selection = window.getSelection();
    if (!prose || !selection || selection.isCollapsed) return;
    if (prose.contains(selection.anchorNode) || prose.contains(selection.focusNode)) {
      selection.removeAllRanges();
    }
  }, []);

  const openNoteModal = useCallback(
    (highlightId: string, initialText: string) => {
      if (editLock.current || editingNoteIdRef.current === highlightId) return;
      if (savingHighlightIdsRef.current?.has(highlightId)) {
        busyNoticeHighlightIdRef.current = highlightId;
        setActionError("该高亮正在保存批注，请稍候完成后再编辑。");
        return;
      }
      if (deletingHighlightIdsRef.current?.has(highlightId)) {
        busyNoticeHighlightIdRef.current = highlightId;
        setActionError("该高亮正在删除中，无法编辑。");
        return;
      }
      onEditingDraftChangeRef.current?.(true);
      editingNoteIdRef.current = highlightId;
      editSessionSeqRef.current += 1;
      saveReqSeqRef.current += 1;
      draftRevisionRef.current += 1;
      busyNoticeHighlightIdRef.current = null;
      setActionError(null);
      setSavingNote(false);
      clearProseSelection();
      setClickedToolbar(null);
      setEditingNoteId(highlightId);
      draftSession.current = crypto.randomUUID();
      draftBaseline.current = initialText;
      draftHandler.current?.(
        draftSession.current,
        highlightId,
        initialText,
        initialText,
        draftRevisionRef.current
      );
      setDraftNoteText(initialText);
    },
    [clearProseSelection]
  );

  // Pure side-effect ordering: never mutate refs or invoke nested setState inside a state updater
  const closeNoteModal = useCallback((onlyIfId?: string) => {
    if (editLock.current) return;
    const currentId = editingNoteIdRef.current;
    if (currentId === null || (!onlyIfId && deletingHighlightIdsRef.current?.has(currentId))) return;
    if (onlyIfId !== undefined && currentId !== onlyIfId) return;
    draftHandler.current?.(
      draftSession.current,
      currentId,
      null,
      draftBaseline.current,
      draftRevisionRef.current
    );
    editingNoteIdRef.current = null;
    editSessionSeqRef.current += 1;
    saveReqSeqRef.current += 1;
    setSavingNote(false);
    setEditingNoteId(null);
  }, []);

  // Notify parent App whether an annotation editor is currently active (protects against background clip switches)
  useEffect(() => {
    onEditingDraftChangeRef.current?.(editingNoteId !== null);
  }, [editingNoteId]);

  // Notify parent App whenever user has an active selection/toolbar/pointer drag (separate from note editor ref)
  useEffect(() => {
    onReadingInteractionChangeRef.current?.(
      Boolean(selectionSnapshot !== null || clickedToolbar !== null || pointerSelectingRef.current)
    );
  }, [selectionSnapshot, clickedToolbar]);

  // Automatically clear stale temporary "正在保存/删除" notice once that highlight's write lock settles
  useEffect(() => {
    const noticeId = busyNoticeHighlightIdRef.current;
    if (!noticeId) return;
    const stillBusy =
      Boolean(savingHighlightIds?.has(noticeId)) || Boolean(deletingHighlightIds?.has(noticeId));
    if (!stillBusy) {
      busyNoticeHighlightIdRef.current = null;
      setActionError(null);
    }
  }, [savingHighlightIds, deletingHighlightIds]);

  // Clear global CSS.highlights registry & invalidate edit sessions strictly on ReaderView unmount
  useEffect(() => {
    return () => {
      editSessionSeqRef.current += 1;
      saveReqSeqRef.current += 1;
      onEditingDraftChangeRef.current?.(false);
      onReadingInteractionChangeRef.current?.(false);
      clearCssHighlights();
    };
  }, []);

  // Reset per-article transient state & clear card height cache on switch or suspend
  useEffect(() => {
    editSessionSeqRef.current += 1;
    saveReqSeqRef.current += 1;
    draftRevisionRef.current += 1;
    editingNoteIdRef.current = null;
    pointerSelectingRef.current = false;
    onReadingInteractionChangeRef.current?.(false);
    setEditingNoteId(null);
    setSavingNote(false);
    setShowToc(false);
    setLightboxSrc(null);
    setActionError(null);
    setNeedsContentSync(false);
    setFetchingFullText(article ? inFlightFullTextIdsRef.current.has(articleKey) : false);
    setFullTextNotice(null);
    cardHeightMapRef.current.clear();

    if (scrollContainerRef.current) {
      if (restoreScrollTop !== null && article) {
        scrollContainerRef.current.scrollTop = restoreScrollTop;
        onConsumeRestoreScroll();
      } else {
        scrollContainerRef.current.scrollTop = 0;
      }
    }
  }, [article?.id]);

  // Invalidate the selection and toolbar on article switches and same-article revisions.
  useEffect(() => {
    contentVersionRef.current += 1;
    clearProseSelection();
    setClickedToolbar(null);
    setNeedsContentSync(false);
  }, [article?.id, article?.contentMarkdown, article?.contentRevision, clearProseSelection]);

  // Prune stale deleted highlight IDs from cardHeightMapRef so cache never leaks
  useEffect(() => {
    const alive = new Set(ownHighlights.map((h) => h.id));
    for (const id of cardHeightMapRef.current.keys()) {
      if (!alive.has(id)) {
        cardHeightMapRef.current.delete(id);
      }
    }
  }, [ownHighlights]);

  // Restore scroll position when returning from hidden/suspended state
  useEffect(() => {
    if (restoreScrollTop !== null && article && scrollContainerRef.current) {
      scrollContainerRef.current.scrollTop = restoreScrollTop;
      onConsumeRestoreScroll();
    }
  }, [restoreScrollTop, article, onConsumeRestoreScroll]);

  // Dismiss popovers/modals cleanly on Escape
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented || deletionPromptActive) return;
      if (lightboxSrc) {
        setLightboxSrc(null);
      } else if (editingNoteId) {
        closeNoteModal();
      } else if (clickedToolbar || selectionSnapshot) {
        setClickedToolbar(null);
        clearProseSelection();
      }
    };
    const onWindowMouseUp = () => {
      if (pointerSelectingRef.current) {
        pointerSelectingRef.current = false;
        onReadingInteractionChangeRef.current?.(Boolean(hasPopoverRef.current));
      }
    };
    window.addEventListener("mouseup", onWindowMouseUp);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mouseup", onWindowMouseUp);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [deletionPromptActive, lightboxSrc, editingNoteId, clickedToolbar, selectionSnapshot, closeNoteModal, clearProseSelection]);

  useEffect(() => {
    if (!benchmarkBridgeRef) return;
    benchmarkBridgeRef.current = {
      getScrollElement: () => scrollContainerRef.current,
      getProseElement: () => proseRef.current,
      getHighlightIndex: () => indexRef.current,
      getResolvedHighlights: () => resolvedRef.current,
      getCurrentArticleId: () => currentArticleIdRef.current,
    };
    return () => {
      benchmarkBridgeRef.current = null;
    };
  }, [benchmarkBridgeRef]);

  // Schedule single batched margin-note layout pass strictly relative to .margin-rail (NEVER called on scroll!)
  const scheduleMarginLayout = useCallback(() => {
    if (layoutRafRef.current !== null) {
      cancelAnimationFrame(layoutRafRef.current);
    }
    layoutRafRef.current = requestAnimationFrame(() => {
      layoutRafRef.current = null;
      const rail = marginRailRef.current;
      if (!rail || resolvedRef.current.length === 0) {
        setMarginPositions([]);
        return;
      }
      const next = computeMarginNotePositions(
        resolvedRef.current,
        rail,
        cardHeightMapRef.current,
        12
      );
      setMarginPositions(next);
    });
  }, []);

  const handleMeasureCard = useCallback(
    (id: string, measured: number) => {
      const prev = cardHeightMapRef.current.get(id);
      if (prev === undefined || Math.abs(prev - measured) > 2) {
        cardHeightMapRef.current.set(id, measured);
        scheduleMarginLayout();
      }
    },
    [scheduleMarginLayout]
  );

  // Resolve ranges & apply CSS.highlights ONLY when rendered DOM or highlights list change (NOT on activeHighlightId click!)
  useLayoutEffect(() => {
    const prose = proseRef.current;
    if (!prose || !rendered) {
      clearCssHighlights();
      resolvedRef.current = [];
      indexRef.current = new Map();
      setResolvedIndexVersion((v) => v + 1);
      setMarginPositions([]);
      return;
    }

    const { resolved, index } = applyCssHighlights(prose, ownHighlights);
    resolvedRef.current = resolved;
    indexRef.current = index;
    setResolvedIndexVersion((v) => v + 1);
    updateActiveHighlightLayer(resolved, activeHighlightId);
    scheduleMarginLayout();

    return () => {
      if (layoutRafRef.current !== null) {
        cancelAnimationFrame(layoutRafRef.current);
        layoutRafRef.current = null;
      }
    };
  }, [rendered, ownHighlights, scheduleMarginLayout]);

  // Cheap O(1) active highlight overlay toggle without re-resolving any Ranges
  useLayoutEffect(() => {
    updateActiveHighlightLayer(resolvedRef.current, activeHighlightId);
  }, [activeHighlightId]);

  // Recompute margin positions ONLY on layout changes (Resize, Fonts ready, Image loads, Margin rail resize)
  useEffect(() => {
    const prose = proseRef.current;
    if (!prose) return;

    const ro = new ResizeObserver(() => scheduleMarginLayout());
    ro.observe(prose);
    if (marginRailRef.current) {
      ro.observe(marginRailRef.current);
      scheduleMarginLayout();
    }

    const onImageLoad = () => scheduleMarginLayout();
    const imgs = Array.from(prose.querySelectorAll("img"));
    imgs.forEach((img) => img.addEventListener("load", onImageLoad));

    let cancelled = false;
    document.fonts?.ready.then(() => {
      if (!cancelled) scheduleMarginLayout();
    });

    return () => {
      cancelled = true;
      ro.disconnect();
      imgs.forEach((img) => img.removeEventListener("load", onImageLoad));
    };
  }, [
    rendered,
    settings.fontSize,
    settings.lineHeight,
    settings.contentWidth,
    settings.fontFamily,
    settings.showMarginNotes,
    narrow,
    scheduleMarginLayout,
  ]);

  // Silent one-shot on-demand full-text upgrade when opening a summary-only rev-1 RSS article.
  // Calls dedicated `onFetchFullTextAuto` (strictly enforces feed `enabled=1 && fetch_full_text=1`
  // on backend) and NEVER wipes active user selection/scroll when deferred.
  useEffect(() => {
    if (!article || !onFetchFullTextAuto) return;
    if (ownHighlights.length > 0) return;
    if (!isLikelySummaryOnlyRssArticle(article)) return;
    const attemptKey = `${articleKey}:${article.contentRevision}`;
    if (
      autoFullTextAttemptedRef.current.has(attemptKey) ||
      inFlightFullTextIdsRef.current.has(articleKey)
    ) {
      return;
    }

    if (autoFullTextAttemptedRef.current.size >= 500) {
      autoFullTextAttemptedRef.current.clear();
    }
    autoFullTextAttemptedRef.current.add(attemptKey);

    const capturedArticleId = article.id;
    const capturedRevision = article.contentRevision;
    inFlightFullTextIdsRef.current.add(articleKey);
    setFetchingFullText(true);

    void onFetchFullTextAuto(capturedArticleId, capturedRevision)
      .then((result) => {
        if (keyRef.current !== articleKey) return;
        const deferred =
          hasPopoverRef.current ||
          pointerSelectingRef.current ||
          editingNoteIdRef.current !== null ||
          (scrollContainerRef.current?.scrollTop ?? 0) > 120;
        if (result.upgraded && !deferred) {
          setFullTextNotice("已自动补全完整正文");
        }
      })
      .catch(() => {
        // Silent fallback to RSS summary on transient network / 429 failures; manual button stays available.
      })
      .finally(() => {
        inFlightFullTextIdsRef.current.delete(articleKey);
        if (keyRef.current === articleKey) {
          setFetchingFullText(false);
        }
      });
  }, [
    article?.id,
    article?.contentRevision,
    article?.sourceType,
    article?.clipFrozenAt,
    article?.trashGeneration,
    article?.wordCount,
    article?.contentMarkdown,
    ownHighlights.length,
    onFetchFullTextAuto,
  ]);

  // Execute highlight jump ONLY after the target article has actually loaded and rendered
  useEffect(() => {
    if (!jumpTarget || !article || article.id !== jumpTarget.articleId || !proseRef.current) {
      return;
    }
    const el = proseRef.current.querySelector(`[data-p-idx="${jumpTarget.paragraphIndex}"]`);
    if (el) {
      el.scrollIntoView({ behavior: "smooth", block: "center" });
    }
    onClearJump();
  }, [jumpTarget, article?.id, rendered, onClearJump]);

  // Auto-dim topbar without triggering React re-renders during scroll + report latest scrollTop via ref callback
  useEffect(() => {
    const scroller = scrollContainerRef.current;
    if (!scroller) return;
    let isDimmed = scroller.scrollTop > 192;
    setDimmed(isDimmed);
    const onScroll = () => {
      const top = scroller.scrollTop;
      onScrollTopChange?.(top);
      if (hasPopoverRef.current) {
        hasPopoverRef.current = false;
        setClickedToolbar(null);
        clearProseSelection();
      }
      const shouldDim = top > 192;
      if (shouldDim !== isDimmed) {
        isDimmed = shouldDim;
        setDimmed(shouldDim);
      }
    };
    scroller.addEventListener("scroll", onScroll, { passive: true });
    return () => scroller.removeEventListener("scroll", onScroll);
  }, [article?.id, article?.contentRevision, restoreScrollTop, onScrollTopChange, clearProseSelection]);

  const openHighlightToolbar = useCallback(
    (hit: HighlightItem, clientX: number, clientY: number) => {
      if (editingNoteIdRef.current !== null) return;
      const anchorRect = getHighlightAnchorRect(resolvedRef.current, hit.id, clientY) ?? {
        left: clientX - 40,
        top: clientY - 10,
        width: 80,
        height: 20,
      };
      clearProseSelection();
      onReadingInteractionChangeRef.current?.(true);
      setClickedToolbar({ highlightId: hit.id, rect: anchorRect });
    },
    [clearProseSelection]
  );

  const handleOpenCardEditor = useCallback(
    (h: HighlightItem) => {
      openNoteModal(h.id, h.note);
    },
    [openNoteModal]
  );

  const handleProseMouseDown = useCallback(() => {
    if (editingNoteIdRef.current !== null) return;
    // A new drag owns the selection even before mouseup captures its final range.
    selectionSeqRef.current += 1;
    pointerSelectingRef.current = true;
    onReadingInteractionChangeRef.current?.(true);
  }, []);

  const handleProseMouseUp = useCallback(() => {
    pointerSelectingRef.current = false;
    if (editingNoteIdRef.current !== null || !proseRef.current || !currentArticleIdRef.current) {
      onReadingInteractionChangeRef.current?.(false);
      return;
    }
    selectionSeqRef.current += 1;
    const anchor = captureSelectionAnchor(proseRef.current);
    if (anchor) {
      setSelectionSnapshot({
        anchor,
        articleId: currentArticleIdRef.current,
        contentVersion: contentVersionRef.current,
      });
      setClickedToolbar(null);
      onReadingInteractionChangeRef.current?.(true);
    } else {
      setSelectionSnapshot(null);
      onReadingInteractionChangeRef.current?.(false);
    }
  }, []);

  const handleOpenExternalUrl = useCallback(
    async (rawUrl: string) => {
      if (!isSafeHttpExternalUrl(rawUrl)) {
        return;
      }
      const capturedArticleId = currentArticleIdRef.current;
      try {
        if (onOpenExternalUrl) {
          await onOpenExternalUrl(rawUrl);
        } else {
          await platform.openExternalUrl(rawUrl);
        }
      } catch (err) {
        if (currentArticleIdRef.current !== capturedArticleId) return;
        const msg = err instanceof Error ? err.message : String(err);
        setActionError(`打开外部链接失败：${msg}`);
      }
    },
    [onOpenExternalUrl]
  );

  const handleProseClick = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      const target = e.target as HTMLElement | null;
      if (!target) return;

      const linkEl = target.closest("a[href]") as HTMLAnchorElement | null;

      // Lightbox strictly accepts kuu-media:// local URLs (never remote fallback).
      // Prevent default navigation if the image is wrapped inside an <a href>.
      if (target.tagName === "IMG") {
        if (linkEl) {
          e.preventDefault();
        }
        const orig = target.getAttribute("data-original-src") || target.getAttribute("src") || "";
        if (isSafeKuuMediaUrl(orig)) {
          setLightboxSrc(orig);
        }
        return;
      }

      // Open http(s) links inside article prose via system browser (skip if user dragged a selection)
      if (linkEl) {
        const sel = window.getSelection();
        if (sel && !sel.isCollapsed) {
          e.preventDefault();
          return;
        }
        const href = linkEl.getAttribute("href") || "";
        if (/^(?:https?:|kuu-local:)/i.test(href.trim())) {
          e.preventDefault();
          if (!isSafeHttpExternalUrl(href)) return;
          void handleOpenExternalUrl(href);
          return;
        }
      }

      const sel = window.getSelection();
      if (sel && !sel.isCollapsed) return;

      const hit = hitTestHighlightAtPoint(indexRef.current, target, e.clientX, e.clientY);
      if (hit) {
        openHighlightToolbar(hit, e.clientX, e.clientY);
      } else {
        setClickedToolbar(null);
      }
    },
    [openHighlightToolbar, handleOpenExternalUrl]
  );

  const handleProseContextMenu = useCallback(
    (e: React.MouseEvent<HTMLDivElement>) => {
      const hit = hitTestHighlightAtPoint(indexRef.current, e.target, e.clientX, e.clientY);
      if (hit) {
        e.preventDefault();
        openHighlightToolbar(hit, e.clientX, e.clientY);
      }
    },
    [openHighlightToolbar]
  );

  const handleDeleteHighlightSafe = useCallback(
    async (highlightId: string, clearSelectionIfSameSeq = false) => {
      if (savingHighlightIdsRef.current?.has(highlightId)) {
        busyNoticeHighlightIdRef.current = highlightId;
        setActionError("该高亮正在保存批注，请稍候完成后再删除。");
        return;
      }
      const capturedArticleId = currentArticleIdRef.current;
      const capturedSeq = selectionSeqRef.current;
      busyNoticeHighlightIdRef.current = null;
      setActionError(null);
      onDismissExternalError?.();
      setDeletingIds((prev) => {
        const next = new Set(prev);
        next.add(highlightId);
        return next;
      });
      try {
        const draft = editingNoteIdRef.current === highlightId
          ? { session: draftSession.current, revision: draftRevisionRef.current, text: draftNoteText }
          : undefined;
        if (!(await onDeleteHighlight(highlightId, draft))) throw new Error("NotFound");
        cardHeightMapRef.current.delete(highlightId);
        if (currentArticleIdRef.current !== capturedArticleId) return;
        setClickedToolbar((prev) => (prev?.highlightId === highlightId ? null : prev));
        closeNoteModal(highlightId);
        if (clearSelectionIfSameSeq && selectionSeqRef.current === capturedSeq) {
          clearProseSelection();
        }
      } catch (err) {
        if (currentArticleIdRef.current !== capturedArticleId) return;
        const msg = err instanceof Error ? err.message : String(err);
        setActionError(`删除高亮失败：${msg}`);
      } finally {
        setDeletingIds((prev) => {
          if (!prev.has(highlightId)) return prev;
          const next = new Set(prev);
          next.delete(highlightId);
          return next;
        });
      }
    },
    [onDeleteHighlight, onDismissExternalError, closeNoteModal, clearProseSelection, draftNoteText]
  );

  const handleDeleteFromSelectionSafe = useCallback(
    async (expectedHighlightId: string) => {
      if (!selectionSnapshot) return;
      // Verify selection still belongs to the exact same article AND content version before resolving
      if (
        selectionSnapshot.articleId !== currentArticleIdRef.current ||
        selectionSnapshot.contentVersion !== contentVersionRef.current
      ) {
        clearProseSelection();
        return;
      }
      // Re-verify against the latest resolved index at click time so concurrent creations never cause wrong deletes
      const liveOverlaps = findOverlappingHighlights(indexRef.current, selectionSnapshot.anchor);
      if (liveOverlaps.length !== 1 || liveOverlaps[0].id !== expectedHighlightId) {
        setActionError("选区内高亮已变化，请直接点击目标高亮进行精准删除。");
        return;
      }
      await handleDeleteHighlightSafe(expectedHighlightId, true);
    },
    [selectionSnapshot, handleDeleteHighlightSafe, clearProseSelection]
  );

  const handleUpdateHighlightSafe = useCallback(
    async (id: string, patch: { color?: HighlightColor; note?: string }): Promise<boolean> => {
      if (savingHighlightIdsRef.current?.has(id) || deletingHighlightIdsRef.current?.has(id)) {
        busyNoticeHighlightIdRef.current = id;
        setActionError("该高亮正在写入中，请稍候完成后再操作。");
        return false;
      }
      const capturedArticleId = currentArticleIdRef.current;
      busyNoticeHighlightIdRef.current = null;
      setActionError(null);
      onDismissExternalError?.();
      try {
        await onUpdateHighlight(id, patch);
        return true;
      } catch (err) {
        if (currentArticleIdRef.current === capturedArticleId) {
          const msg = err instanceof Error ? err.message : String(err);
          setActionError(`更新高亮失败：${msg}`);
        }
        return false;
      }
    },
    [onUpdateHighlight, onDismissExternalError]
  );

  const handleUpdateFromSelectionSafe = useCallback(
    async (expectedHighlightId: string, patch: { color?: HighlightColor; note?: string }) => {
      if (!selectionSnapshot) return;
      if (
        selectionSnapshot.articleId !== currentArticleIdRef.current ||
        selectionSnapshot.contentVersion !== contentVersionRef.current
      ) {
        clearProseSelection();
        return;
      }
      const capturedSeq = selectionSeqRef.current;
      const liveOverlaps = findOverlappingHighlights(indexRef.current, selectionSnapshot.anchor);
      if (liveOverlaps.length !== 1 || liveOverlaps[0].id !== expectedHighlightId) {
        setActionError("选区内高亮已变化，请直接点击目标高亮进行操作。");
        return;
      }
      const ok = await handleUpdateHighlightSafe(expectedHighlightId, patch);
      if (ok && selectionSeqRef.current === capturedSeq) {
        clearProseSelection();
      }
    },
    [selectionSnapshot, handleUpdateHighlightSafe, clearProseSelection]
  );

  const handleOpenNoteFromSelectionSafe = useCallback(
    (expectedHighlightId: string) => {
      if (!selectionSnapshot) return;
      if (
        selectionSnapshot.articleId !== currentArticleIdRef.current ||
        selectionSnapshot.contentVersion !== contentVersionRef.current
      ) {
        clearProseSelection();
        return;
      }
      const liveOverlaps = findOverlappingHighlights(indexRef.current, selectionSnapshot.anchor);
      if (liveOverlaps.length !== 1 || liveOverlaps[0].id !== expectedHighlightId) {
        setActionError("选区内高亮已变化，请直接点击目标高亮编辑批注。");
        return;
      }
      const target = liveOverlaps[0];
      openNoteModal(target.id, target.note);
    },
    [selectionSnapshot, openNoteModal, clearProseSelection]
  );

  const handleQuickHighlight = async (color: HighlightColor, shouldOpenNote = false) => {
    if (!article || !selectionSnapshot || creatingHighlightRef.current) return;
    if (
      selectionSnapshot.articleId !== article.id ||
      selectionSnapshot.contentVersion !== contentVersionRef.current
    ) {
      clearProseSelection();
      return;
    }
    const anchor = selectionSnapshot.anchor;
    // Disallow overlapping/duplicate highlights: never stack a second highlight over existing ones.
    const liveOverlaps = findOverlappingHighlights(indexRef.current, anchor);
    if (liveOverlaps.length === 1) {
      if (shouldOpenNote) {
        handleOpenNoteFromSelectionSafe(liveOverlaps[0].id);
      } else {
        await handleUpdateFromSelectionSafe(liveOverlaps[0].id, { color });
      }
      return;
    }
    if (liveOverlaps.length > 1) {
      setActionError("选区包含多条已有高亮，不支持重复高亮；请直接点击目标高亮编辑或删除。");
      return;
    }
    const capturedArticleId = article.id;
    const capturedContentRevision = article.contentRevision;
    const capturedContentVer = contentVersionRef.current;
    const capturedSeq = selectionSeqRef.current;
    const myEditSeq = shouldOpenNote ? ++editSessionSeqRef.current : editSessionSeqRef.current;
    creatingHighlightRef.current = true;
    setCreatingHighlight(true);
    setActionError(null);
    setNeedsContentSync(false);
    try {
      const created = await onCreateHighlight({
        articleId: capturedArticleId,
        color,
        quote: anchor.quote,
        prefix: anchor.prefix,
        suffix: anchor.suffix,
        paragraphIndex: anchor.paragraphIndex,
        endParagraphIndex: anchor.endParagraphIndex,
        startOffset: anchor.startOffset,
        endOffset: anchor.endOffset,
        note: "",
        expectedContentRevision: capturedContentRevision,
      });
      if (
        currentArticleIdRef.current !== capturedArticleId ||
        contentVersionRef.current !== capturedContentVer
      ) {
        return;
      }
      if (selectionSeqRef.current !== capturedSeq || editSessionSeqRef.current !== myEditSeq) return;
      if (shouldOpenNote) {
        openNoteModal(created.id, "");
      } else {
        clearProseSelection();
      }
    } catch (err) {
      if (currentArticleIdRef.current !== capturedArticleId) return;
      const msg = err instanceof Error ? err.message : String(err);
      setNeedsContentSync(isContentRevisionConflictError(msg));
      setActionError(`创建高亮失败：${msg}`);
    } finally {
      creatingHighlightRef.current = false;
      setCreatingHighlight(false);
    }
  };

  const handleFetchFullText = async () => {
    if (
      !article ||
      !onFetchFullText ||
      fetchingFullText ||
      inFlightFullTextIdsRef.current.has(articleKey)
    ) {
      return;
    }
    if (ownHighlights.length > 0) {
      setFullTextNotice("已有高亮，已保留原文");
      return;
    }
    const capturedArticleId = article.id;
    const capturedRevision = article.contentRevision;
    inFlightFullTextIdsRef.current.add(articleKey);
    setFetchingFullText(true);
    setFullTextNotice(null);
    setActionError(null);
    try {
      const result = await onFetchFullText(capturedArticleId, capturedRevision);
      if (keyRef.current !== articleKey) return;
      if (result.upgraded) {
        // The update event may have deferred this revision. Only the body
        // change effect can dismiss the selection and its toolbar.
        setFullTextNotice("已抓取完整正文");
      } else if (result.reason) {
        setFullTextNotice(
          result.reason === "ArticleFrozen" ? "这篇文章已主动剪存，已保留原文" : result.reason
        );
      }
    } catch (err) {
      if (keyRef.current !== articleKey) return;
      const msg = err instanceof Error ? err.message : String(err);
      setActionError(
        msg.includes("ArticleFrozen") ? "这篇文章已主动剪存，已保留原文" : `抓取全文失败：${msg}`
      );
    } finally {
      inFlightFullTextIdsRef.current.delete(articleKey);
      if (keyRef.current === articleKey) {
        setFetchingFullText(false);
      }
    }
  };

  const copyQuoteText = useCallback(
    async (clicked?: HighlightItem) => {
      const prose = proseRef.current;
      if (!article || !prose) return;
      const seq = selectionSeqRef.current;
      const version = contentVersionRef.current;
      const edit = editSessionSeqRef.current;
      const selection = window.getSelection();
      const count = selection?.rangeCount ?? 0;
      // A Range is live. Snapshot endpoints by value before the asynchronous write.
      const endpoints = count === 1 ? selection!.getRangeAt(0) : null;
      const { startContainer, startOffset, endContainer, endOffset } = endpoints ?? {};
      // Re-read the actual selection. Keyboard changes do not fire mouseup.
      const resolved = resolvedRef.current;
      let target: ReturnType<typeof quoteBounds>;
      let quote: string;
      if (clicked) {
        quote = clicked.quote;
        target = resolved.find((hit) => hit.highlight.id === clicked.id);
      } else {
        if (!endpoints || endpoints.collapsed || !prose.contains(endpoints.commonAncestorContainer)) {
          setActionError("选区已变化，请重新选择要复制的文字。");
          return;
        }
        quote = selection!.toString();
        if (!quote.trim()) return;
        if (quote === quote.trim()) target = quoteBounds(prose, endpoints);
      }
      const matches = target ? resolved.filter((hit) =>
        hit.paragraphIndex === target.paragraphIndex &&
        hit.endParagraphIndex === target.endParagraphIndex &&
        hit.startOffset === target.startOffset && hit.endOffset === target.endOffset
      ) : [];
      const unique = matches.length === 1 ? matches[0] : undefined;
      const note = unique && (clicked || endpoints?.toString() === unique.range.toString())
        ? unique.highlight.note
        : undefined;
      const current = () => seq === selectionSeqRef.current && version === contentVersionRef.current &&
        edit === editSessionSeqRef.current && currentArticleIdRef.current === article.id;
      try {
        await navigator.clipboard.writeText(markdownQuote(quote, article, note));
        if (!current()) return;
        const live = window.getSelection();
        if ((live?.rangeCount ?? 0) !== count || count > 1) return;
        if (count === 1) {
          const range = live!.getRangeAt(0);
          if (range.startContainer !== startContainer || range.startOffset !== startOffset ||
              range.endContainer !== endContainer || range.endOffset !== endOffset) return;
        }
        setActionError(null);
        clearProseSelection();
        setClickedToolbar(null);
      } catch {
        if (current()) setActionError("复制失败，请允许访问剪贴板后重试。");
      }
    },
    [article, clearProseSelection]
  );

  const handleSaveNote = async () => {
    if (!editingNoteId || savingNote) return;
    const targetId = editingNoteId;
    const myEditSeq = editSessionSeqRef.current;
    const myDraftRev = draftRevisionRef.current;
    const mySaveSeq = ++saveReqSeqRef.current;
    const submittedNote = draftNoteText;
    setSavingNote(true);
    try {
      const ok = await handleUpdateHighlightSafe(targetId, { note: submittedNote });
      // Release saving state for this exact request BEFORE potentially advancing editSessionSeqRef on close
      if (saveReqSeqRef.current === mySaveSeq) {
        setSavingNote(false);
      }
      // Only close modal if neither the edit session NOR the draft text changed while saving
      if (
        ok &&
        editSessionSeqRef.current === myEditSeq &&
        draftRevisionRef.current === myDraftRev
      ) {
        closeNoteModal(targetId);
        scheduleMarginLayout();
      } else if (ok) {
        scheduleMarginLayout();
      }
    } finally {
      if (saveReqSeqRef.current === mySaveSeq) {
        setSavingNote(false);
      }
    }
  };

  const activeHighlight = useMemo(
    () => ownHighlights.find((h) => h.id === editingNoteId) ?? null,
    [ownHighlights, editingNoteId]
  );

  // A save before moving to trash can succeed while this editor stays open.
  useLayoutEffect(() => {
    if (activeHighlight) draftBaseline.current = activeHighlight.note;
  }, [activeHighlight]);

  const toolbarHighlight = useMemo(
    () =>
      clickedToolbar
        ? ownHighlights.find((h) => h.id === clickedToolbar.highlightId) ?? null
        : null,
    [ownHighlights, clickedToolbar]
  );

  // Synced with resolvedIndexVersion and contentVersion so stale selections NEVER match new content
  const overlappingForSelection = useMemo(() => {
    if (
      !selectionSnapshot ||
      selectionSnapshot.articleId !== article?.id ||
      selectionSnapshot.contentVersion !== contentVersionRef.current
    ) {
      return [];
    }
    void resolvedIndexVersion;
    return findOverlappingHighlights(indexRef.current, selectionSnapshot.anchor);
  }, [selectionSnapshot, article?.id, resolvedIndexVersion]);

  const positionLookup = useMemo(() => {
    const m = new Map<string, number>();
    for (const p of marginPositions) m.set(p.highlightId, p.top);
    return m;
  }, [marginPositions]);

  // Persistence errors from coordinator ALWAYS outrank temporary local notices;
  // dismissing clears ONLY the message the user is actually looking at.
  const showingExternalError = Boolean(externalError);
  const visibleError = externalError || actionError;
  const syncLatestHandler = onSyncLatestArticle ?? onRetryLoad;
  const dismissVisibleError = () => {
    if (showingExternalError) {
      onDismissExternalError?.();
    } else {
      busyNoticeHighlightIdRef.current = null;
      setNeedsContentSync(false);
      setActionError(null);
    }
  };

  if (!article || !rendered) {
    return (
      <main className="reader-shell">
        <header className="reader-topbar" data-tauri-drag-region>
          <div className="topbar-drag-spacer" data-tauri-drag-region />
        </header>
        {visibleError && (
          <div
            style={{
              padding: "8px 16px",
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
            <button className="icon-btn" onClick={dismissVisibleError}>
              <X size={13} />
            </button>
          </div>
        )}
        <div className="empty-state">
          <img
            src="/kuu-icon.png"
            alt="Kuu"
            draggable={false}
            style={{ width: 56, height: 56, marginBottom: 4, opacity: 0.94 }}
          />
          <div
            style={{
              fontFamily: "Charter, Songti SC, Georgia, serif",
              fontSize: 32,
              letterSpacing: "0.14em",
              opacity: 0.4,
            }}
          >
            Kuu
          </div>
          {loadError ? (
            <>
              <div style={{ fontSize: 13, color: "#b91c1c" }}>{loadError}</div>
              {onRetryLoad && (
                <button className="btn" onClick={onRetryLoad}>
                  重新加载
                </button>
              )}
            </>
          ) : (
            <div style={{ fontSize: 13 }}>从左侧选择一篇文章开始安静阅读</div>
          )}
        </div>
      </main>
    );
  }

  const notedHighlights = ownHighlights.filter((h) => trimNote(h.note).length > 0);

  const dates = articleDates(article);
  return (
    <main className="reader-shell">
      <header
        className={`reader-topbar ${dimmed ? "dimmed" : ""} ${focusMode ? "focus-mode" : ""}`}
        data-tauri-drag-region
      >
        <div className="toolbar-group">
          <button
            className="icon-btn"
            onClick={onToggleFocus}
            title={focusMode ? "退出专注模式 (⌘\\)" : "专注模式 (⌘\\)"}
          >
            {focusMode ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
            <span>{focusMode ? "显示栏" : "专注"}</span>
          </button>
          <button
            ref={tocButtonRef}
            className={`icon-btn ${showToc ? "active" : ""}`}
            disabled={rendered.toc.length === 0}
            onClick={() => setShowToc((v) => !v)}
            title="大纲目录"
          >
            <ListTree size={14} />
            <span>大纲 ({rendered.toc.length})</span>
          </button>
        </div>

        <div className="topbar-drag-spacer" data-tauri-drag-region />

        <div className="toolbar-group">
          {article.sourceType === "rss" && article.clipFrozenAt == null && onFetchFullText && (
            <button
              className="icon-btn"
              disabled={fetchingFullText || ownHighlights.length > 0}
              onClick={handleFetchFullText}
              title={
                ownHighlights.length > 0
                  ? "已有高亮，已保留原文"
                  : fetchingFullText
                    ? "正在抓取原文全文..."
                    : "尝试从原文网页抓取完整正文"
              }
            >
              {fetchingFullText ? (
                <Loader2 size={14} className="kuu-spin" />
              ) : (
                <FileText size={14} />
              )}
              <span>{fetchingFullText ? "抓取中..." : "抓取全文"}</span>
            </button>
          )}
          <button
            className={`icon-btn ${article.isStarred ? "active" : ""}`}
            onClick={() => onUpdateArticle({ isStarred: !article.isStarred })}
            title="星标"
          >
            <Star size={14} fill={article.isStarred ? "currentColor" : "none"} />
          </button>
          <button
            className={article.status === "library" ? "icon-btn active" : "icon-btn"}
            onClick={() =>
              onUpdateArticle({
                status: article.status === "library" ? "inbox" : "library",
              })
            }
            title={article.status === "library" ? "移回暂存箱" : "移入文库"}
          >
            <BookOpen size={14} />
            <span>{article.status === "library" ? "移回暂存箱" : "入文库"}</span>
          </button>
          <button
            className={article.status === "archive" ? "icon-btn active" : "icon-btn"}
            onClick={() =>
              onUpdateArticle({
                status: article.status === "archive" ? "inbox" : "archive",
              })
            }
            title={article.status === "archive" ? "移回暂存箱" : "归档"}
          >
            <Archive size={14} />
          </button>
          <button
            className={`icon-btn ${showTypo ? "active" : ""}`}
            onClick={() => setShowTypo((v) => !v)}
            title="纸张与排版设置"
          >
            <Type size={14} />
          </button>
          <div
            className="reader-more"
            onKeyDown={(e) => {
              if (e.key === "Escape") setMoreOpen(false);
            }}
            onBlur={(e) => {
              if (e.relatedTarget && !e.currentTarget.contains(e.relatedTarget)) setMoreOpen(false);
            }}
          >
            <button
              className="icon-btn more-trigger"
              aria-expanded={moreOpen}
              aria-label="更多操作"
              onClick={() => setMoreOpen((x) => !x)}
            >
              •••
            </button>
            <div
              className={moreOpen ? "reader-extra open" : "reader-extra"}
              onClick={() => setMoreOpen(false)}
            >
              <ArtifactAction key={article.id} article={article} />
              <button className="icon-btn" onClick={onDeleteArticle} title="移入回收站">
                <Trash2 size={14} />
              </button>
            </div>
          </div>
        </div>
      </header>

      {loadError && (
        <div
          style={{
            padding: "8px 16px",
            background: "rgba(185, 28, 28, 0.08)",
            color: "#b91c1c",
            fontSize: 12.5,
            display: "flex",
            justifyContent: "space-between",
            alignItems: "center",
            gap: 10,
            borderBottom: "1px solid var(--border-subtle)",
          }}
        >
          <span>{loadError}</span>
          {onRetryLoad && (
            <button className="btn" style={{ padding: "3px 10px", fontSize: 12 }} onClick={onRetryLoad}>
              重新加载
            </button>
          )}
        </div>
      )}

      {deferredClipArticleId && !activeHighlight && (
        <div
          style={{
            padding: "8px 16px",
            background: "var(--surface)",
            color: "var(--ink-secondary)",
            fontSize: 12.5,
            display: "flex",
            justifyContent: "space-between",
            alignItems: "center",
            gap: 10,
            borderBottom: "1px solid var(--border-subtle)",
          }}
        >
          <span>新文章已剪存到暂存箱（已保留当前阅读进度）</span>
          <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
            {onOpenDeferredClip && (
              <button
                className="btn"
                style={{ padding: "3px 10px", fontSize: 12 }}
                onClick={() => onOpenDeferredClip(deferredClipArticleId)}
              >
                前往阅读
              </button>
            )}
            {onDismissDeferredClip && (
              <button className="icon-btn" onClick={onDismissDeferredClip}>
                <X size={13} />
              </button>
            )}
          </div>
        </div>
      )}

      {visibleError && (
        <div
          style={{
            padding: "8px 16px",
            background: "rgba(185, 28, 28, 0.08)",
            color: "#b91c1c",
            fontSize: 12.5,
            display: "flex",
            justifyContent: "space-between",
            alignItems: "center",
            gap: 10,
            borderBottom: "1px solid var(--border-subtle)",
          }}
        >
          <span>{visibleError}</span>
          <div style={{ display: "flex", alignItems: "center", gap: 6, flexShrink: 0 }}>
            {!showingExternalError &&
              needsContentSync &&
              !activeHighlight &&
              syncLatestHandler && (
                <button
                  type="button"
                  className="btn"
                  style={{ padding: "3px 10px", fontSize: 12 }}
                  onClick={() => {
                    setNeedsContentSync(false);
                    setActionError(null);
                    syncLatestHandler();
                  }}
                >
                  同步最新正文
                </button>
              )}
            <button className="icon-btn" onClick={dismissVisibleError}>
              <X size={13} />
            </button>
          </div>
        </div>
      )}

      {pendingFullTextReady && !visibleError && (
        <div
          style={{
            padding: "8px 16px",
            background: "var(--surface)",
            color: "var(--ink-secondary)",
            fontSize: 12.5,
            display: "flex",
            justifyContent: "space-between",
            alignItems: "center",
            gap: 10,
            borderBottom: "1px solid var(--border-subtle)",
          }}
        >
          <span>完整正文已就绪（已保留当前阅读与选区状态）</span>
          <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
            {onApplyPendingFullText && (
              <button
                type="button"
                className="btn"
                style={{ padding: "3px 10px", fontSize: 12 }}
                onClick={onApplyPendingFullText}
              >
                切换查看
              </button>
            )}
            {onDismissPendingFullText && (
              <button className="icon-btn" onClick={onDismissPendingFullText}>
                <X size={13} />
              </button>
            )}
          </div>
        </div>
      )}

      {fullTextNotice && !visibleError && !pendingFullTextReady && (
        <div
          style={{
            padding: "8px 16px",
            background: "var(--surface)",
            color: "var(--ink-secondary)",
            fontSize: 12.5,
            display: "flex",
            justifyContent: "space-between",
            alignItems: "center",
            borderBottom: "1px solid var(--border-subtle)",
          }}
        >
          <span>{fullTextNotice}</span>
          <button className="icon-btn" onClick={() => setFullTextNotice(null)}>
            <X size={13} />
          </button>
        </div>
      )}

      {!visibleError &&
        !pendingFullTextReady &&
        !fullTextNotice &&
        !fetchingFullText &&
        ownHighlights.length === 0 &&
        onFetchFullText &&
        isLikelySummaryOnlyRssArticle(article) && (
          <div
            style={{
              padding: "7px 16px",
              background: "var(--surface)",
              color: "var(--ink-muted)",
              fontSize: 12,
              display: "flex",
              justifyContent: "space-between",
              alignItems: "center",
              gap: 10,
              borderBottom: "1px solid var(--border-subtle)",
            }}
          >
            <span>当前 RSS 条目仅包含摘要，可在订阅设置中开启「自动抓取全文」或立即手动补全</span>
            <button
              type="button"
              className="btn"
              style={{ padding: "3px 10px", fontSize: 11.5, flexShrink: 0 }}
              onClick={handleFetchFullText}
            >
              抓取全文
            </button>
          </div>
        )}

      {showToc && rendered.toc.length > 0 && (
        <aside ref={tocDrawerRef} className="toc-drawer">
          <div
            style={{
              display: "flex",
              justifyContent: "space-between",
              alignItems: "center",
              marginBottom: 8,
            }}
          >
            <div style={{ fontSize: 11, color: "var(--ink-muted)" }}>文档大纲</div>
            <button
              type="button"
              className="icon-btn"
              style={{ padding: "2px 4px" }}
              onClick={() => setShowToc(false)}
              title="关闭大纲"
              aria-label="关闭大纲"
            >
              <X size={13} />
            </button>
          </div>
          {rendered.toc.map((h) => (
            <button
              key={h.id}
              className="toc-heading-btn"
              style={{ paddingLeft: (h.level - 1) * 12 + 6 }}
              onClick={() => {
                const headingEl = Array.from(
                  proseRef.current?.querySelectorAll("h1, h2, h3, h4") ?? []
                ).find((el) => el.id === h.id);
                headingEl?.scrollIntoView?.({ behavior: "smooth", block: "start" });
                setShowToc(false);
              }}
            >
              {h.text}
            </button>
          ))}
        </aside>
      )}

      {showTypo && (
        <div className="popover-panel">
          <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
            <strong style={{ fontSize: 13 }}>纸张与微排版</strong>
            <button className="icon-btn" onClick={() => setShowTypo(false)}>
              <X size={14} />
            </button>
          </div>

          <div>
            <div className="field-label" style={{ marginBottom: 6 }}>纸面主题</div>
            <div style={{ display: "grid", gridTemplateColumns: "repeat(4, 1fr)", gap: 6 }}>
              {(
                [
                  ["paper", "宣纸白"],
                  ["warm", "暖米纸"],
                  ["stone", "墨灰"],
                  ["ink", "夜间"],
                ] as [ReaderTheme, string][]
              ).map(([key, label]) => (
                <button
                  key={key}
                  className={`btn ${settings.theme === key ? "primary" : ""}`}
                  style={{ padding: "5px 4px", fontSize: 11.5 }}
                  onClick={() => onUpdateSettings({ theme: key })}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          <div>
            <div className="field-label" style={{ marginBottom: 6 }}>字体风格</div>
            <div style={{ display: "grid", gridTemplateColumns: "repeat(2, 1fr)", gap: 6 }}>
              {(
                [
                  ["serif", "宋体"],
                  ["kai", "楷体（若已安装）"],
                  ["sans", "黑体"],
                  ["mono-editorial", "等宽文档"],
                ] as [ReaderFontFamily, string][]
              ).map(([key, label]) => (
                <button
                  key={key}
                  className={`btn ${settings.fontFamily === key ? "primary" : ""}`}
                  style={{ padding: "5px 6px", fontSize: 11.5 }}
                  title={key === "kai" ? "优先使用已安装的霞鹜文楷，否则使用系统楷体或衬线字体" : undefined}
                  onClick={() => onUpdateSettings({ fontFamily: key })}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          <label className="field-group" style={{ marginBottom: 0 }}>
            <span className="field-label">字号：{settings.fontSize}px</span>
            <input
              type="range"
              min={14}
              max={23}
              value={settings.fontSize}
              onChange={(e) => onUpdateSettings({ fontSize: Number(e.target.value) })}
            />
          </label>

          <label className="field-group" style={{ marginBottom: 0 }}>
            <span className="field-label">行高：{settings.lineHeight.toFixed(2)}</span>
            <input
              type="range"
              min={1.5}
              max={2.1}
              step={0.04}
              value={settings.lineHeight}
              onChange={(e) => onUpdateSettings({ lineHeight: Number(e.target.value) })}
            />
          </label>

          <label className="field-group" style={{ marginBottom: 0 }}>
            <span className="field-label">行宽：{settings.contentWidth}px</span>
            <input
              type="range"
              min={580}
              max={820}
              step={20}
              value={settings.contentWidth}
              onChange={(e) => onUpdateSettings({ contentWidth: Number(e.target.value) })}
            />
          </label>

          <label style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12.5 }}>
            <input
              type="checkbox"
              checked={settings.paperGrain}
              onChange={(e) => onUpdateSettings({ paperGrain: e.target.checked })}
            />
            <span>纸张纤维微肌理</span>
          </label>

          <label style={{ display: "flex", alignItems: "center", gap: 8, fontSize: 12.5 }}>
            <input
              type="checkbox"
              disabled={narrow}
              checked={!narrow && settings.showMarginNotes}
              onChange={(e) => onUpdateSettings({ showMarginNotes: e.target.checked })}
            />
            <span>{narrow ? "加宽窗口后可开启右侧批注" : "右侧留白批注"}</span>
          </label>
        </div>
      )}

      <div className="reader-scroll-container" ref={scrollContainerRef}>
        <div
          className="reader-stage"
          style={
            {
              "--reader-font-size": `${settings.fontSize}px`,
              "--reader-line-height": String(settings.lineHeight),
              "--reader-width": `${settings.contentWidth}px`,
            } as React.CSSProperties
          }
        >
          <article className="reader-prose-column">
            <header className="article-header">
              <h1 className="article-title">{article.displayTitle}</h1>
              <div className="article-byline">
                {article.author && <span>{article.author}</span>}
                {publicSource(article.originalUrl) && article.siteName && <span>{article.siteName}</span>}
                <span title={dates.title}>{dates.published ? "发布于 " + dates.published : "剪存于 " + dates.clipped}</span>
                <span>{article.wordCount.toLocaleString()} 字</span>
                <span>约 {article.readingTimeMin} 分钟</span>
                {publicSource(article.originalUrl) && isSafeHttpExternalUrl(article.originalUrl) && (
                  <a
                    href={article.originalUrl}
                    target="_blank"
                    rel="noopener noreferrer"
                    onClick={(e) => {
                      e.preventDefault();
                      const sel = window.getSelection();
                      if (sel && !sel.isCollapsed) return;
                      void handleOpenExternalUrl(article.originalUrl);
                    }}
                  >
                    原文链接 <ExternalLink size={11} style={{ verticalAlign: "-1px" }} />
                  </a>
                )}
              </div>
            </header>

            <div
              ref={proseRef}
              className={`kuu-prose font-${settings.fontFamily}`}
              onMouseDown={handleProseMouseDown}
              onMouseUp={handleProseMouseUp}
              onClick={handleProseClick}
              onContextMenu={handleProseContextMenu}
              dangerouslySetInnerHTML={proseHtml}
            />
          </article>

          {!narrow && settings.showMarginNotes && notedHighlights.length > 0 && (
            <aside className="margin-rail" ref={marginRailRef} aria-label="批注">
              {notedHighlights.map((h) => {
                const top = positionLookup.get(h.id);
                if (top === undefined) return null;
                return (
                  <MarginNoteCard
                    key={h.id}
                    highlight={h}
                    top={top}
                    active={activeHighlightId === h.id}
                    deleting={
                      deletingIds.has(h.id) ||
                      Boolean(deletingHighlightIds?.has(h.id)) ||
                      Boolean(savingHighlightIds?.has(h.id))
                    }
                    onMeasure={handleMeasureCard}
                    onOpenEditor={handleOpenCardEditor}
                    onDelete={handleDeleteHighlightSafe}
                  />
                );
              })}
            </aside>
          )}
        </div>
      </div>

      {/* Text selection floating popover (disallows duplicate/overlapping highlights; switches to edit controls on 1 overlap) */}
      {selectionAnchor && (() => {
        const singleOverlap =
          overlappingForSelection.length === 1 ? overlappingForSelection[0] : null;
        const hasMultiOverlap = overlappingForSelection.length > 1;
        const singleOverlapBusy = singleOverlap
          ? deletingIds.has(singleOverlap.id) ||
            Boolean(deletingHighlightIds?.has(singleOverlap.id)) ||
            Boolean(savingHighlightIds?.has(singleOverlap.id))
          : false;
        return (
          <div
            className="selection-popover"
            style={{
              left: Math.max(
                16,
                Math.min(
                  window.innerWidth - 340,
                  selectionAnchor.rect.left + selectionAnchor.rect.width / 2 - 135
                )
              ),
              top: Math.max(52, selectionAnchor.rect.top - 46),
            }}
          >
            {!hasMultiOverlap && (
              <>
                {COLORS.map((c) => (
                  <button
                    key={c}
                    className={`swatch-btn swatch-${c}`}
                    disabled={singleOverlap ? singleOverlapBusy : creatingHighlight}
                    style={
                      singleOverlap
                        ? {
                            outline: singleOverlap.color === c ? "2px solid var(--ink)" : "none",
                            outlineOffset: 2,
                          }
                        : undefined
                    }
                    title={singleOverlap ? `切换已有高亮颜色 (${c})` : `高亮 (${c})`}
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() =>
                      singleOverlap
                        ? void handleUpdateFromSelectionSafe(singleOverlap.id, { color: c })
                        : void handleQuickHighlight(c, false)
                    }
                  />
                ))}
                <button
                  className="icon-btn"
                  disabled={singleOverlap ? singleOverlapBusy : creatingHighlight}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() =>
                    singleOverlap
                      ? handleOpenNoteFromSelectionSafe(singleOverlap.id)
                      : void handleQuickHighlight("amber", true)
                  }
                  title={
                    singleOverlap
                      ? singleOverlap.note
                        ? "编辑已有批注"
                        : "为已有高亮添加批注"
                      : "高亮并写批注"
                  }
                >
                  <MessageSquarePlus size={14} />
                  <span>{singleOverlap?.note ? "编辑批注" : "批注"}</span>
                </button>
              </>
            )}
            <button
              className="icon-btn"
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => void copyQuoteText()}
              title="复制 Markdown 引用"
            >
              <Copy size={13} />
            </button>
            {singleOverlap && (
              <>
                <div className="selection-divider" />
                <button
                  className="icon-btn danger"
                  disabled={singleOverlapBusy}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => handleDeleteFromSelectionSafe(singleOverlap.id)}
                  title={`删除高亮：「${singleOverlap.quote.slice(0, 24)}」`}
                >
                  <Trash2 size={13} />
                  <span>删除高亮</span>
                </button>
              </>
            )}
            {hasMultiOverlap && (
              <>
                <div className="selection-divider" />
                <span
                  style={{ fontSize: 11.5, color: "var(--ink-muted)", padding: "0 4px" }}
                  title="选区包含多条已有高亮，不支持重复高亮；请直接点击目标高亮编辑或删除"
                >
                  {overlappingForSelection.length} 条重叠 · 点选删
                </span>
              </>
            )}
          </div>
        );
      })()}

      {/* Inline floating toolbar when clicking or right-clicking any existing highlight */}
      {clickedToolbar && toolbarHighlight && !editingNoteId && (
        <div
          className="selection-popover"
          style={{
            left: Math.max(
              16,
              Math.min(
                window.innerWidth - 340,
                clickedToolbar.rect.left + clickedToolbar.rect.width / 2 - 150
              )
            ),
            top: Math.max(52, clickedToolbar.rect.top - 46),
          }}
        >
          {COLORS.map((c) => (
            <button
              key={c}
              className={`swatch-btn swatch-${c}`}
              disabled={
                Boolean(savingHighlightIds?.has(toolbarHighlight.id)) ||
                Boolean(deletingHighlightIds?.has(toolbarHighlight.id)) ||
                deletingIds.has(toolbarHighlight.id)
              }
              style={{
                outline: toolbarHighlight.color === c ? "2px solid var(--ink)" : "none",
                outlineOffset: 2,
              }}
              title={`切换颜色 (${c})`}
              onMouseDown={(e) => e.preventDefault()}
              onClick={async () => {
                const capturedSeq = selectionSeqRef.current;
                const ok = await handleUpdateHighlightSafe(toolbarHighlight.id, { color: c });
                if (ok && selectionSeqRef.current === capturedSeq) {
                  clearProseSelection();
                  setClickedToolbar(null);
                }
              }}
            />
          ))}
          <div className="selection-divider" />
          <button
            className="icon-btn"
            disabled={
              Boolean(savingHighlightIds?.has(toolbarHighlight.id)) ||
              Boolean(deletingHighlightIds?.has(toolbarHighlight.id)) ||
              deletingIds.has(toolbarHighlight.id)
            }
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => openNoteModal(toolbarHighlight.id, toolbarHighlight.note)}
            title={
              savingHighlightIds?.has(toolbarHighlight.id)
                ? "正在保存批注"
                : toolbarHighlight.note
                  ? "编辑批注"
                  : "添加批注"
            }
          >
            <MessageSquarePlus size={14} />
            <span>
              {savingHighlightIds?.has(toolbarHighlight.id)
                ? "保存中..."
                : toolbarHighlight.note
                  ? "编辑批注"
                  : "批注"}
            </span>
          </button>
          <button
            className="icon-btn"
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => void copyQuoteText(toolbarHighlight)}
            title="复制 Markdown 引用"
          >
            <Copy size={13} />
          </button>
          <div className="selection-divider" />
          <button
            className="icon-btn danger"
            disabled={
              deletingIds.has(toolbarHighlight.id) ||
              Boolean(deletingHighlightIds?.has(toolbarHighlight.id)) ||
              Boolean(savingHighlightIds?.has(toolbarHighlight.id))
            }
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => handleDeleteHighlightSafe(toolbarHighlight.id)}
            title="删除高亮"
          >
            <Trash2 size={13} />
            <span>删除</span>
          </button>
        </div>
      )}

      {/* Annotation editor modal */}
      {activeHighlight && (
        <div className="modal-backdrop" onClick={() => closeNoteModal()}>
          <div className="modal-card" style={{ maxWidth: 460 }} onClick={(e) => e.stopPropagation()}>
            <div className="modal-header">
              <h3 className="modal-title">高亮与批注</h3>
              <button className="icon-btn" onClick={() => closeNoteModal()}>
                <X size={15} />
              </button>
            </div>
            <blockquote
              style={{
                margin: "0 0 12px",
                padding: "8px 12px",
                borderLeft: "3px solid var(--quote-bar)",
                background: "var(--bg)",
                borderRadius: 6,
                fontSize: 13,
              }}
            >
              {activeHighlight.quote}
            </blockquote>

            <div style={{ display: "flex", gap: 8, marginBottom: 12 }}>
              {COLORS.map((c) => (
                <button
                  key={c}
                  className={`swatch-btn swatch-${c}`}
                  style={{
                    outline: activeHighlight.color === c ? "2px solid var(--ink)" : "none",
                    outlineOffset: 2,
                  }}
                  onClick={() => handleUpdateHighlightSafe(activeHighlight.id, { color: c })}
                />
              ))}
            </div>

            <div className="field-group">
              <span className="field-label">批注内容</span>
              <textarea
                className="text-area"
                rows={4}
                placeholder="记录你的思考、问题或双链线索..."
                readOnly={editingLocked || deletingIds.has(activeHighlight.id) || deletingHighlightIds?.has(activeHighlight.id)}
                value={draftNoteText}
                onChange={(e) => {
                  draftRevisionRef.current += 1;
                  draftHandler.current?.(
                    draftSession.current,
                    editingNoteId!,
                    e.target.value,
                    draftBaseline.current,
                    draftRevisionRef.current
                  );
                  setDraftNoteText(e.target.value);
                }}
                autoFocus
              />
            </div>

            {deferredClipArticleId && (
              <div
                style={{
                  fontSize: 12,
                  color: "var(--ink-muted)",
                  marginBottom: 10,
                }}
              >
                提示：后台已剪存新文章到暂存箱，完成当前批注后可前往阅读。
              </div>
            )}

            <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
              <button
                className="btn"
                style={{ color: "#b91c1c" }}
                disabled={
                  savingNote ||
                  deletingIds.has(activeHighlight.id) ||
                  Boolean(deletingHighlightIds?.has(activeHighlight.id)) ||
                  Boolean(savingHighlightIds?.has(activeHighlight.id))
                }
                onClick={() => handleDeleteHighlightSafe(activeHighlight.id)}
              >
                <Trash2 size={13} />{" "}
                {deletingIds.has(activeHighlight.id) || deletingHighlightIds?.has(activeHighlight.id)
                  ? "删除中..."
                  : "删除高亮"}
              </button>
              <div style={{ display: "flex", gap: 8 }}>
                <button className="btn" onClick={() => closeNoteModal()}>
                  取消
                </button>
                <button
                  className="btn primary"
                  disabled={
                    savingNote ||
                    Boolean(savingHighlightIds?.has(activeHighlight.id)) ||
                    Boolean(deletingHighlightIds?.has(activeHighlight.id)) ||
                    deletingIds.has(activeHighlight.id)
                  }
                  onClick={handleSaveNote}
                >
                  {savingNote || savingHighlightIds?.has(activeHighlight.id)
                    ? "保存中..."
                    : "保存批注"}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}

      {lightboxSrc && (
        <div className="modal-backdrop" onClick={() => setLightboxSrc(null)}>
          <img
            src={lightboxSrc}
            alt="原图预览"
            style={{
              maxWidth: "92vw",
              maxHeight: "90vh",
              borderRadius: 8,
              boxShadow: "0 18px 60px rgba(0,0,0,0.5)",
            }}
          />
        </div>
      )}
    </main>
  );
}
