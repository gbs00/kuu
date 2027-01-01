import { trimNote } from "./articleDisplay";
import type { HighlightColor, HighlightItem } from "@kuu/shared";

export interface ResolvedHighlight {
  highlight: HighlightItem;
  range: Range;
  paragraphIndex: number;
  endParagraphIndex: number;
  /** Resolved UTF-16 character offset within paragraphIndex */
  startOffset: number;
  /** Resolved UTF-16 character offset within endParagraphIndex */
  endOffset: number;
  length: number;
}

export type ParagraphHighlightIndex = Map<number, ResolvedHighlight[]>;

export interface MarginNotePosition {
  highlightId: string;
  top: number;
}

export interface SelectionAnchor {
  quote: string;
  prefix: string;
  suffix: string;
  paragraphIndex: number;
  endParagraphIndex: number;
  startOffset: number;
  endOffset: number;
  rect: { left: number; top: number; width: number; height: number };
}

const ALL_COLORS: HighlightColor[] = ["amber", "sage", "sky", "rose", "lavender"];

interface TextSegment {
  node: Text;
  start: number;
  end: number;
}

interface BlockCacheEntry {
  block: Element;
  fullText: string;
  segments: TextSegment[];
}

function collectTextSegments(container: Element): { fullText: string; segments: TextSegment[] } {
  const doc = container.ownerDocument;
  const walker = doc.createTreeWalker(container, NodeFilter.SHOW_TEXT);
  const segments: TextSegment[] = [];
  let fullText = "";
  let current = walker.nextNode();
  while (current) {
    const textNode = current as Text;
    const val = textNode.nodeValue || "";
    if (val.length > 0) {
      const start = fullText.length;
      fullText += val;
      segments.push({ node: textNode, start, end: fullText.length });
    }
    current = walker.nextNode();
  }
  return { fullText, segments };
}

function locateCharPosition(
  segments: TextSegment[],
  charPos: number,
  isEnd: boolean
): { node: Text; offset: number } | null {
  if (segments.length === 0) return null;
  const maxLen = segments[segments.length - 1].end;
  const clamped = Math.max(0, Math.min(maxLen, charPos));
  if (clamped === 0) {
    return { node: segments[0].node, offset: 0 };
  }

  for (const seg of segments) {
    if (!isEnd && clamped >= seg.start && clamped < seg.end) {
      return { node: seg.node, offset: clamped - seg.start };
    }
    if (isEnd && clamped > seg.start && clamped <= seg.end) {
      return { node: seg.node, offset: clamped - seg.start };
    }
  }

  const last = segments[segments.length - 1];
  return { node: last.node, offset: last.end - last.start };
}

function createRangeFromCharOffsets(
  doc: Document,
  segments: TextSegment[],
  startChar: number,
  endChar: number
): Range | null {
  if (segments.length === 0 || endChar <= startChar) return null;
  const start = locateCharPosition(segments, startChar, false);
  const end = locateCharPosition(segments, endChar, true);
  if (!start || !end) return null;
  const range = doc.createRange();
  range.setStart(start.node, start.offset);
  range.setEnd(end.node, end.offset);
  return range;
}

const MAX_SIDE_CANDIDATES = 16;
const MAX_CROSS_PAIR_CHECKS = 32;

/**
 * Finds at most `maxCount` occurrences of `needle` closest to `targetPos` in O(maxCount) steps
 * by scanning outward with indexOf/lastIndexOf, preventing O(m*n) memory/CPU blowups on repeated text.
 */
function findNearestOccurrences(
  haystack: string,
  needle: string,
  targetPos: number,
  maxCount: number
): number[] {
  if (!needle || maxCount <= 0) return [];
  const clamped = Math.max(0, Math.min(haystack.length, targetPos));
  const collected = new Set<number>();

  // Scan left from targetPos
  let leftCursor = clamped;
  for (let i = 0; i < maxCount && leftCursor >= 0; i++) {
    const idx = haystack.lastIndexOf(needle, leftCursor);
    if (idx === -1) break;
    collected.add(idx);
    leftCursor = idx - 1;
  }

  // Scan right from targetPos
  let rightCursor = clamped;
  for (let i = 0; i < maxCount && rightCursor <= haystack.length; i++) {
    const idx = haystack.indexOf(needle, rightCursor);
    if (idx === -1) break;
    collected.add(idx);
    rightCursor = idx + 1;
  }

  return Array.from(collected)
    .sort((a, b) => Math.abs(a - clamped) - Math.abs(b - clamped))
    .slice(0, maxCount);
}

function findAllOccurrences(haystack: string, needle: string): number[] {
  if (!needle) return [];
  const positions: number[] = [];
  let cursor = 0;
  while (cursor <= haystack.length) {
    const idx = haystack.indexOf(needle, cursor);
    if (idx === -1) break;
    positions.push(idx);
    cursor = idx + 1;
  }
  return positions;
}

function findBestQuoteIndex(
  fullText: string,
  quote: string,
  prefix: string,
  suffix: string,
  preferredStart: number
): number {
  const occurrences = findAllOccurrences(fullText, quote);

  if (occurrences.length === 0) return -1;
  if (occurrences.length === 1) return occurrences[0];

  let bestIdx = occurrences[0];
  let bestScore = -Infinity;

  for (const idx of occurrences) {
    let score = 0;
    if (prefix) {
      const actualPrefix = fullText.slice(Math.max(0, idx - prefix.length), idx);
      if (actualPrefix.endsWith(prefix)) score += 100;
    }
    if (suffix) {
      const actualSuffix = fullText.slice(idx + quote.length, idx + quote.length + suffix.length);
      if (actualSuffix.startsWith(suffix)) score += 100;
    }
    score -= Math.abs(idx - preferredStart) * 0.01;
    if (score > bestScore) {
      bestScore = score;
      bestIdx = idx;
    }
  }

  return bestIdx;
}

function buildBlockCache(proseRoot: Element): Map<number, BlockCacheEntry> {
  const cache = new Map<number, BlockCacheEntry>();
  proseRoot.querySelectorAll("[data-p-idx]").forEach((block) => {
    const idx = Number(block.getAttribute("data-p-idx"));
    if (Number.isNaN(idx)) return;
    const { fullText, segments } = collectTextSegments(block);
    cache.set(idx, { block, fullText, segments });
  });
  return cache;
}

function normalizeCrossParagraphText(s: string): string {
  // Selection.toString() inserts block newlines between <p> tags whereas Range.toString() concatenates raw text nodes.
  return s.replace(/\s+/g, "");
}

function tryBuildVerifiedCrossRange(
  doc: Document,
  startEntry: BlockCacheEntry,
  endEntry: BlockCacheEntry,
  startChar: number,
  endChar: number,
  expectedNorm: string
): Range | null {
  if (
    startChar < 0 ||
    startChar > startEntry.fullText.length ||
    endChar < 0 ||
    endChar > endEntry.fullText.length
  ) {
    return null;
  }
  const startPos = locateCharPosition(startEntry.segments, startChar, false);
  const endPos = locateCharPosition(endEntry.segments, endChar, true);
  if (!startPos || !endPos) return null;

  const range = doc.createRange();
  range.setStart(startPos.node, startPos.offset);
  range.setEnd(endPos.node, endPos.offset);

  const actualNorm = normalizeCrossParagraphText(range.toString());
  if (!actualNorm || actualNorm !== expectedNorm) {
    return null;
  }
  return range;
}

interface ResolvedRangeMatch {
  range: Range;
  startP: number;
  endP: number;
  startOffset: number;
  endOffset: number;
}

function resolveCrossParagraphRange(
  doc: Document,
  cache: Map<number, BlockCacheEntry>,
  highlight: HighlightItem
): ResolvedRangeMatch | null {
  const startEntry = cache.get(highlight.paragraphIndex);
  const endEntry = cache.get(highlight.endParagraphIndex);
  if (!startEntry || !endEntry) return null;

  const expectedNorm = normalizeCrossParagraphText(highlight.quote);
  if (!expectedNorm) return null;

  // 1. Fast path: verify stored offsets directly first so repeated prefix/suffix text never clobbers an exact anchor
  const exactRange = tryBuildVerifiedCrossRange(
    doc,
    startEntry,
    endEntry,
    highlight.startOffset,
    highlight.endOffset,
    expectedNorm
  );
  if (exactRange) {
    return {
      range: exactRange,
      startP: highlight.paragraphIndex,
      endP: highlight.endParagraphIndex,
      startOffset: highlight.startOffset,
      endOffset: highlight.endOffset,
    };
  }

  // 2. Bounded outward fallback: collect at most MAX_SIDE_CANDIDATES nearest prefix/suffix hits
  //    per side and check at most MAX_CROSS_PAIR_CHECKS closest pairs so repeated text NEVER blows up.
  const startSet = new Set<number>([
    Math.max(0, Math.min(startEntry.fullText.length, highlight.startOffset)),
  ]);
  if (highlight.prefix) {
    const targetPrefixPos = Math.max(0, highlight.startOffset - highlight.prefix.length);
    for (const pos of findNearestOccurrences(
      startEntry.fullText,
      highlight.prefix,
      targetPrefixPos,
      MAX_SIDE_CANDIDATES
    )) {
      startSet.add(pos + highlight.prefix.length);
    }
  }

  const endSet = new Set<number>([
    Math.max(0, Math.min(endEntry.fullText.length, highlight.endOffset)),
  ]);
  if (highlight.suffix) {
    for (const pos of findNearestOccurrences(
      endEntry.fullText,
      highlight.suffix,
      highlight.endOffset,
      MAX_SIDE_CANDIDATES
    )) {
      endSet.add(pos);
    }
  }

  const startList = Array.from(startSet)
    .sort((a, b) => Math.abs(a - highlight.startOffset) - Math.abs(b - highlight.startOffset))
    .slice(0, MAX_SIDE_CANDIDATES);
  const endList = Array.from(endSet)
    .sort((a, b) => Math.abs(a - highlight.endOffset) - Math.abs(b - highlight.endOffset))
    .slice(0, MAX_SIDE_CANDIDATES);

  const pairs: Array<{ s: number; e: number; dist: number }> = [];
  for (const s of startList) {
    for (const e of endList) {
      pairs.push({
        s,
        e,
        dist: Math.abs(s - highlight.startOffset) + Math.abs(e - highlight.endOffset),
      });
    }
  }
  pairs.sort((a, b) => a.dist - b.dist);

  const budget = Math.min(pairs.length, MAX_CROSS_PAIR_CHECKS);
  for (let i = 0; i < budget; i++) {
    const { s, e } = pairs[i];
    const range = tryBuildVerifiedCrossRange(doc, startEntry, endEntry, s, e, expectedNorm);
    if (range) {
      return {
        range,
        startP: highlight.paragraphIndex,
        endP: highlight.endParagraphIndex,
        startOffset: s,
        endOffset: e,
      };
    }
  }

  return null;
}

function resolveSingleParagraphWithCache(
  doc: Document,
  cache: Map<number, BlockCacheEntry>,
  highlight: HighlightItem
): ResolvedRangeMatch | null {
  const primary = cache.get(highlight.paragraphIndex);
  if (primary && primary.fullText) {
    const idx = findBestQuoteIndex(
      primary.fullText,
      highlight.quote,
      highlight.prefix,
      highlight.suffix,
      highlight.startOffset
    );
    if (idx !== -1) {
      const endOff = idx + highlight.quote.length;
      const r = createRangeFromCharOffsets(doc, primary.segments, idx, endOff);
      if (r) {
        return {
          range: r,
          startP: highlight.paragraphIndex,
          endP: highlight.paragraphIndex,
          startOffset: idx,
          endOffset: endOff,
        };
      }
    }
  }

  // Fallback neighborhood scan if light layout shifts moved paragraph indices
  const entries = Array.from(cache.entries()).sort(
    ([a], [b]) => Math.abs(a - highlight.paragraphIndex) - Math.abs(b - highlight.paragraphIndex)
  );
  for (const [pIdx, entry] of entries) {
    if (pIdx === highlight.paragraphIndex || !entry.fullText) continue;
    const idx = findBestQuoteIndex(
      entry.fullText,
      highlight.quote,
      highlight.prefix,
      highlight.suffix,
      highlight.startOffset
    );
    if (idx !== -1) {
      const endOff = idx + highlight.quote.length;
      const r = createRangeFromCharOffsets(doc, entry.segments, idx, endOff);
      if (r) {
        return {
          range: r,
          startP: pIdx,
          endP: pIdx,
          startOffset: idx,
          endOffset: endOff,
        };
      }
    }
  }

  return null;
}

export function supportsCssCustomHighlight(): boolean {
  return (
    typeof CSS !== "undefined" &&
    "highlights" in CSS &&
    typeof (globalThis as unknown as { Highlight?: unknown }).Highlight === "function"
  );
}

/**
 * Resolves all highlights (single-paragraph & cross-paragraph) using a single cached DOM pass,
 * registers color layers into CSS.highlights (zero DOM mutation), and builds a paragraph -> highlights index.
 */
export function applyCssHighlights(
  proseRoot: Element,
  highlights: HighlightItem[]
): { resolved: ResolvedHighlight[]; index: ParagraphHighlightIndex } {
  const doc = proseRoot.ownerDocument;
  const cache = buildBlockCache(proseRoot);
  const resolved: ResolvedHighlight[] = [];
  const index: ParagraphHighlightIndex = new Map();
  const byColor = new Map<HighlightColor, Range[]>();
  for (const c of ALL_COLORS) byColor.set(c, []);

  for (const h of highlights) {
    const isCross = h.endParagraphIndex > h.paragraphIndex;
    const match = isCross
      ? resolveCrossParagraphRange(doc, cache, h)
      : resolveSingleParagraphWithCache(doc, cache, h);
    if (!match) continue;

    const entry: ResolvedHighlight = {
      highlight: h,
      range: match.range,
      paragraphIndex: match.startP,
      endParagraphIndex: match.endP,
      startOffset: match.startOffset,
      endOffset: match.endOffset,
      length: h.quote.length,
    };
    resolved.push(entry);

    // Register cross-paragraph highlights in every spanned paragraph bucket for accurate click hit-testing
    for (let p = match.startP; p <= match.endP; p++) {
      const bucket = index.get(p) ?? [];
      bucket.push(entry);
      index.set(p, bucket);
    }

    const colorList = byColor.get(h.color) ?? [];
    colorList.push(match.range);
    byColor.set(h.color, colorList);
  }

  if (supportsCssCustomHighlight()) {
    const HighlightCtor = (
      globalThis as unknown as { Highlight: new (...ranges: AbstractRange[]) => unknown }
    ).Highlight;
    const registry = (CSS as unknown as { highlights: Map<string, unknown> }).highlights;

    for (const c of ALL_COLORS) {
      const key = `kuu-hl-${c}`;
      const ranges = byColor.get(c) ?? [];
      if (ranges.length > 0) {
        registry.set(key, new HighlightCtor(...ranges));
      } else {
        registry.delete(key);
      }
    }
  }

  return { resolved, index };
}

/**
 * Updates ONLY the active highlight overlay layer without re-resolving any Ranges.
 */
export function updateActiveHighlightLayer(
  resolved: ResolvedHighlight[],
  activeHighlightId: string | null
): void {
  if (!supportsCssCustomHighlight()) return;
  const HighlightCtor = (
    globalThis as unknown as { Highlight: new (...ranges: AbstractRange[]) => unknown }
  ).Highlight;
  const registry = (CSS as unknown as { highlights: Map<string, unknown> }).highlights;

  if (!activeHighlightId) {
    registry.delete("kuu-hl-active");
    return;
  }
  const hit = resolved.find((r) => r.highlight.id === activeHighlightId);
  if (hit) {
    registry.set("kuu-hl-active", new HighlightCtor(hit.range));
  } else {
    registry.delete("kuu-hl-active");
  }
}

export function clearCssHighlights(): void {
  if (!supportsCssCustomHighlight()) return;
  const registry = (CSS as unknown as { highlights: Map<string, unknown> }).highlights;
  for (const c of ALL_COLORS) {
    registry.delete(`kuu-hl-${c}`);
  }
  registry.delete("kuu-hl-active");
}

/**
 * Discrete click hit-tester using the paragraph -> highlights index.
 * Accepts Element or Text targets and applies comfortable vertical/horizontal tolerance
 * so clicks within the generous line-height band reliably hit the highlight.
 * Overlap priority: shortest highlight range first, then most recently created.
 */
export function hitTestHighlightAtPoint(
  index: ParagraphHighlightIndex,
  target: EventTarget | null,
  clientX: number,
  clientY: number,
  padX = 3,
  padY = 5
): HighlightItem | null {
  const el =
    target instanceof Element
      ? target
      : target instanceof Node
        ? target.parentElement
        : null;
  if (!el) return null;
  const block = el.closest("[data-p-idx]");
  if (!block) return null;
  const pIdx = Number(block.getAttribute("data-p-idx"));
  const candidates = index.get(pIdx);
  if (!candidates || candidates.length === 0) return null;

  const hits: ResolvedHighlight[] = [];
  for (const entry of candidates) {
    const rects = entry.range.getClientRects();
    for (let i = 0; i < rects.length; i++) {
      const r = rects[i];
      if (
        clientX >= r.left - padX &&
        clientX <= r.right + padX &&
        clientY >= r.top - padY &&
        clientY <= r.bottom + padY
      ) {
        hits.push(entry);
        break;
      }
    }
  }

  if (hits.length === 0) return null;

  hits.sort((a, b) => {
    if (a.length !== b.length) return a.length - b.length;
    return b.highlight.createdAt - a.highlight.createdAt;
  });

  return hits[0].highlight;
}

/**
 * Finds resolved highlights overlapping a newly captured text selection using the ACTUALLY
 * RESOLVED paragraph/character offsets (never drifted raw DB offsets), avoiding false-positive deletes.
 */
export function findOverlappingHighlights(
  index: ParagraphHighlightIndex,
  anchor: Pick<SelectionAnchor, "paragraphIndex" | "endParagraphIndex" | "startOffset" | "endOffset">
): HighlightItem[] {
  const seen = new Set<string>();
  const matches: ResolvedHighlight[] = [];

  for (let p = anchor.paragraphIndex; p <= anchor.endParagraphIndex; p++) {
    const bucket = index.get(p);
    if (!bucket) continue;
    for (const entry of bucket) {
      if (seen.has(entry.highlight.id)) continue;
      const hStartP = entry.paragraphIndex;
      const hEndP = entry.endParagraphIndex;
      const hStartOff = entry.startOffset;
      const hEndOff = entry.endOffset;

      // Strict half-open interval comparison on (paragraph, resolvedOffset) tuples
      const selBeforeHl =
        anchor.endParagraphIndex < hStartP ||
        (anchor.endParagraphIndex === hStartP && anchor.endOffset <= hStartOff);
      const selAfterHl =
        anchor.paragraphIndex > hEndP ||
        (anchor.paragraphIndex === hEndP && anchor.startOffset >= hEndOff);

      if (!selBeforeHl && !selAfterHl) {
        seen.add(entry.highlight.id);
        matches.push(entry);
      }
    }
  }

  matches.sort((a, b) => {
    if (a.length !== b.length) return a.length - b.length;
    return b.highlight.createdAt - a.highlight.createdAt;
  });

  return matches.map((m) => m.highlight);
}

/**
 * Returns the viewport bounding rect of a resolved highlight closest to preferredY (the click Y),
 * preferring on-screen client rects so multi-screen highlights anchor the toolbar right where clicked.
 */
export function getHighlightAnchorRect(
  resolved: ResolvedHighlight[],
  highlightId: string,
  preferredY?: number
): { left: number; top: number; width: number; height: number } | null {
  const entry = resolved.find((r) => r.highlight.id === highlightId);
  if (!entry) return null;

  const rects = Array.from(entry.range.getClientRects()).filter(
    (r) => r.width > 0 || r.height > 0
  );
  let chosen: DOMRect | undefined;

  if (rects.length > 0) {
    if (typeof preferredY === "number") {
      const vh = typeof window !== "undefined" ? window.innerHeight : 900;
      const visible = rects.filter((r) => r.bottom >= 0 && r.top <= vh);
      const pool = visible.length > 0 ? visible : rects;
      chosen = pool.reduce((best, cur) => {
        const bestDist = Math.abs((best.top + best.bottom) / 2 - preferredY);
        const curDist = Math.abs((cur.top + cur.bottom) / 2 - preferredY);
        return curDist < bestDist ? cur : best;
      });
    } else {
      chosen = rects[0];
    }
  } else {
    const fallback = entry.range.getBoundingClientRect();
    if (fallback && (fallback.width > 0 || fallback.height > 0)) {
      chosen = fallback;
    }
  }

  if (!chosen) return null;
  return {
    left: chosen.left,
    top: chosen.top,
    width: chosen.width,
    height: chosen.height,
  };
}

/**
 * Computes static `top` coordinates (fractional CSS px) strictly relative to `.margin-rail`
 * (the exact positioning containing block inside the shared scroll container), eliminating padding drift.
 */
export function computeMarginNotePositions(
  resolved: ResolvedHighlight[],
  marginRail: HTMLElement,
  cardHeights: Map<string, number>,
  minGap = 12
): MarginNotePosition[] {
  const railTop = marginRail.getBoundingClientRect().top;

  const rawItems = resolved
    .filter((entry) => trimNote(entry.highlight.note).length > 0)
    .map((entry) => {
      const rect = entry.range.getBoundingClientRect();
      // Exact subpixel delta relative to margin-rail containing block (no 44px stage padding drift!)
      const desiredTop = Math.max(0, rect.top - railTop);
      return {
        highlightId: entry.highlight.id,
        desiredTop,
        height: cardHeights.get(entry.highlight.id) ?? 78,
      };
    })
    .sort((a, b) => a.desiredTop - b.desiredTop);

  const placed: MarginNotePosition[] = [];
  let cursorBottom = 0;

  for (const item of rawItems) {
    const top = Math.max(item.desiredTop, cursorBottom);
    placed.push({ highlightId: item.highlightId, top });
    cursorBottom = top + item.height + minGap;
  }

  return placed;
}

/**
 * Captures both single-paragraph and cross-paragraph Selections with whitespace-synchronized offsets.
 */
export function captureSelectionAnchor(proseRoot: Element): SelectionAnchor | null {
  const sel = window.getSelection();
  if (!sel || sel.isCollapsed || sel.rangeCount === 0) return null;
  const range = sel.getRangeAt(0);
  if (!proseRoot.contains(range.commonAncestorContainer)) return null;

  const rawQuote = sel.toString();
  const quote = rawQuote.trim();
  if (quote.length < 2) return null;

  const leadingTrim = rawQuote.length - rawQuote.trimStart().length;
  const trailingTrim = rawQuote.length - rawQuote.trimEnd().length;

  const startEl =
    range.startContainer.nodeType === Node.ELEMENT_NODE
      ? (range.startContainer as Element)
      : range.startContainer.parentElement;
  const endEl =
    range.endContainer.nodeType === Node.ELEMENT_NODE
      ? (range.endContainer as Element)
      : range.endContainer.parentElement;

  const startBlock = startEl?.closest("[data-p-idx]");
  const endBlock = endEl?.closest("[data-p-idx]") ?? startBlock;
  if (!startBlock || !endBlock) return null;

  const paragraphIndex = Number(startBlock.getAttribute("data-p-idx"));
  const endParagraphIndex = Math.max(paragraphIndex, Number(endBlock.getAttribute("data-p-idx")));

  const { fullText: startText } = collectTextSegments(startBlock);
  const { fullText: endText } =
    endBlock === startBlock ? { fullText: startText } : collectTextSegments(endBlock);

  const preStart = startBlock.ownerDocument.createRange();
  preStart.selectNodeContents(startBlock);
  preStart.setEnd(range.startContainer, range.startOffset);
  const startOffset = Math.min(startText.length, preStart.toString().length + leadingTrim);

  let endOffset: number;
  if (endBlock === startBlock) {
    endOffset = Math.min(startText.length, startOffset + quote.length);
  } else {
    const preEnd = endBlock.ownerDocument.createRange();
    preEnd.selectNodeContents(endBlock);
    preEnd.setEnd(range.endContainer, range.endOffset);
    endOffset = Math.max(0, preEnd.toString().length - trailingTrim);
  }

  const prefix = startText.slice(Math.max(0, startOffset - 24), startOffset);
  const suffix = endText.slice(endOffset, Math.min(endText.length, endOffset + 24));

  const rect = range.getBoundingClientRect();
  return {
    quote,
    prefix,
    suffix,
    paragraphIndex,
    endParagraphIndex,
    startOffset,
    endOffset,
    rect: {
      left: rect.left,
      top: rect.top,
      width: rect.width,
      height: rect.height,
    },
  };
}
