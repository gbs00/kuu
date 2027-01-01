// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import type { HighlightItem } from "@kuu/shared";
import {
  applyCssHighlights,
  captureSelectionAnchor,
  computeMarginNotePositions,
  findOverlappingHighlights,
  getHighlightAnchorRect,
  hitTestHighlightAtPoint,
} from "./highlightEngine.js";
import { renderArticleMarkdown } from "./markdownRenderer.js";

function makeHighlight(overrides: Partial<HighlightItem>): HighlightItem {
  return {
    trashGeneration: "0",
    id: "h1",
    articleDisplayTitle: "测试文章",
    articleId: "a1",
    color: "amber",
    quote: "本地优先阅读器",
    prefix: "",
    suffix: "",
    paragraphIndex: 0,
    endParagraphIndex: 0,
    startOffset: 0,
    endOffset: 7,
    note: "",
    tags: [],
    createdAt: 1000,
    updatedAt: 1000,
    ...overrides,
  };
}

describe("highlightEngine", () => {
  it("resolves ranges across inline tags, prioritizes shorter overlap, and uses resolved offsets for overlap detection", () => {
    const root = document.createElement("div");
    root.innerHTML = `<p data-p-idx="0">前缀空（Kuu）无限少。打造一款<strong>本地优先阅读器</strong>与知识沉淀工具。</p>`;
    document.body.appendChild(root);

    // Intentionally supply drifted DB offsets [0, 7) to mirror legacy seeded highlights
    const drifted = makeHighlight({
      id: "drifted",
      quote: "本地优先阅读器",
      startOffset: 0,
      endOffset: 7,
      createdAt: 1000,
    });
    const outer = makeHighlight({
      id: "outer",
      quote: "一款本地优先阅读器与知识",
      startOffset: 0,
      endOffset: 12,
      createdAt: 2000,
    });

    const { resolved, index } = applyCssHighlights(root, [outer, drifted]);
    expect(resolved).toHaveLength(2);
    expect(index.get(0)).toHaveLength(2);

    const resolvedDrifted = resolved.find((r) => r.highlight.id === "drifted")!;
    const resolvedOuter = resolved.find((r) => r.highlight.id === "outer")!;
    // Resolved startOffset must match actual position in paragraph (16), NOT stale DB 0
    expect(resolvedDrifted.startOffset).toBe(16);
    expect(resolvedDrifted.endOffset).toBe(23);
    expect(resolvedOuter.startOffset).toBe(14);

    for (const entry of resolved) {
      entry.range.getClientRects = () =>
        [
          {
            left: 10,
            top: 10,
            right: 120,
            bottom: 30,
            width: 110,
            height: 20,
            x: 10,
            y: 10,
            toJSON: () => ({}),
          } as DOMRect,
        ] as unknown as DOMRectList;
    }

    const pEl = root.querySelector("strong")!;
    const hit = hitTestHighlightAtPoint(index, pEl, 50, 20);
    expect(hit?.id).toBe("drifted");

    // Vertical line-height tolerance (+4px below tight glyph box) and Text node targets both hit
    const textNode = pEl.firstChild!;
    expect(hitTestHighlightAtPoint(index, textNode, 50, 34)?.id).toBe("drifted");

    // Selecting BEFORE the actual highlight ([0, 10), e.g. "无限少") must NOT falsely match stale DB [0, 7)
    expect(
      findOverlappingHighlights(index, {
        paragraphIndex: 0,
        endParagraphIndex: 0,
        startOffset: 0,
        endOffset: 10,
      })
    ).toHaveLength(0);

    // Adjacent non-overlapping range ending exactly where outer starts (14) must NOT match
    expect(
      findOverlappingHighlights(index, {
        paragraphIndex: 0,
        endParagraphIndex: 0,
        startOffset: 10,
        endOffset: 14,
      })
    ).toHaveLength(0);

    // Overlapping actual range [16, 20) transitions cleanly from 1 -> 2 when a second highlight resolves
    const singleOnly = applyCssHighlights(root, [drifted]);
    expect(
      findOverlappingHighlights(singleOnly.index, {
        paragraphIndex: 0,
        endParagraphIndex: 0,
        startOffset: 16,
        endOffset: 20,
      }).map((h) => h.id)
    ).toEqual(["drifted"]);

    const overlaps = findOverlappingHighlights(index, {
      paragraphIndex: 0,
      endParagraphIndex: 0,
      startOffset: 16,
      endOffset: 20,
    });
    expect(overlaps.map((h) => h.id)).toEqual(["drifted", "outer"]);

    root.remove();
  });

  it("bounds work on massive 5,000-repetition cross-paragraph fallback without hanging", () => {
    const root = document.createElement("div");
    const repeated = "丙丁".repeat(5000);
    root.innerHTML = `<p data-p-idx="0">${repeated}</p><p data-p-idx="1">${repeated}</p>`;
    document.body.appendChild(root);

    const worstCase = makeHighlight({
      id: "cross-5k-repeat",
      quote: "不存在的漂移引文\n用于触发最坏预算",
      prefix: "丙丁",
      suffix: "丙丁",
      paragraphIndex: 0,
      endParagraphIndex: 1,
      startOffset: 4000,
      endOffset: 4000,
    });

    const t0 = performance.now();
    const res = applyCssHighlights(root, [worstCase]);
    const elapsed = performance.now() - t0;

    expect(res.resolved).toHaveLength(0);
    // Must complete well under 250ms (typically <10ms) instead of O(mn) freeze
    expect(elapsed).toBeLessThan(250);

    root.remove();
  });

  it("matches exact rendered DOM offset (18) for seeded welcome blockquote highlight", () => {
    const welcomeMd = `# 欢迎来到 Kuu · 本地优先的静心阅读空间\n\n> **空（Kuu）**——无限少，亦无限多。把外界喧嚣的信息流挡在门外，只为真正值得停留的文字留出一张温润的书桌。\n`;
    const rendered = renderArticleMarkdown(
      welcomeMd,
      {},
      "欢迎来到 Kuu · 本地优先的静心阅读空间"
    );
    const root = document.createElement("div");
    root.innerHTML = rendered.html;
    document.body.appendChild(root);

    const quote = "把外界喧嚣的信息流挡在门外，只为真正值得停留的文字留出一张温润的书桌。";
    const welcomeHl = makeHighlight({
      id: "welcome-hl",
      quote,
      paragraphIndex: 1,
      endParagraphIndex: 1,
      startOffset: 18,
      endOffset: 18 + quote.length,
    });

    const { resolved } = applyCssHighlights(root, [welcomeHl]);
    expect(resolved).toHaveLength(1);
    expect(resolved[0].startOffset).toBe(18);
    expect(resolved[0].endOffset).toBe(18 + quote.length);

    root.remove();
  });

  it("restores cross-paragraph highlights including repeated suffix/prefix and chooses nearest anchor rect", () => {
    const root = document.createElement("div");
    root.innerHTML = `<p data-p-idx="0">甲乙结尾内容</p><p data-p-idx="1">丙丁丙丁后续</p>`;
    document.body.appendChild(root);

    // Stored suffix "丙丁" appears at BOTH index 0 and index 2 in paragraph 1!
    const cross = makeHighlight({
      id: "cross-repeated",
      quote: "结尾内容\n丙丁",
      prefix: "甲乙",
      suffix: "丙丁",
      paragraphIndex: 0,
      endParagraphIndex: 1,
      startOffset: 2,
      endOffset: 2,
    });

    const { resolved, index } = applyCssHighlights(root, [cross]);
    expect(resolved).toHaveLength(1);
    expect(resolved[0].startOffset).toBe(2);
    expect(resolved[0].endOffset).toBe(2);
    expect(index.get(0)?.[0].highlight.id).toBe("cross-repeated");
    expect(index.get(1)?.[0].highlight.id).toBe("cross-repeated");

    // Also succeeds when stored offsets drifted slightly and repeated suffix needs candidate enumeration
    const crossDrifted = makeHighlight({
      id: "cross-repeated-drifted",
      quote: "结尾内容\n丙丁",
      prefix: "甲乙",
      suffix: "丙丁",
      paragraphIndex: 0,
      endParagraphIndex: 1,
      startOffset: 1,
      endOffset: 3,
    });
    const driftedRes = applyCssHighlights(root, [crossDrifted]);
    expect(driftedRes.resolved).toHaveLength(1);
    expect(driftedRes.resolved[0].startOffset).toBe(2);
    expect(driftedRes.resolved[0].endOffset).toBe(2);

    // Multi-rect anchor picks the rect closest to click Y
    resolved[0].range.getClientRects = () =>
      [
        { left: 10, top: -200, right: 100, bottom: -180, width: 90, height: 20, x: 10, y: -200, toJSON: () => ({}) } as DOMRect,
        { left: 10, top: 320, right: 100, bottom: 340, width: 90, height: 20, x: 10, y: 320, toJSON: () => ({}) } as DOMRect,
      ] as unknown as DOMRectList;
    const anchor = getHighlightAnchorRect(resolved, "cross-repeated", 330);
    expect(anchor?.top).toBe(320);

    // If quote no longer matches paragraph text, fail closed
    const shifted = makeHighlight({
      id: "cross-shifted",
      quote: "完全不匹配的引文内容",
      paragraphIndex: 0,
      endParagraphIndex: 1,
      startOffset: 0,
      endOffset: 5,
    });
    const shiftedResult = applyCssHighlights(root, [shifted]);
    expect(shiftedResult.resolved).toHaveLength(0);

    root.remove();
  });

  it("computes margin note top relative to margin-rail origin without padding drift", () => {
    const root = document.createElement("div");
    root.innerHTML = `<p data-p-idx="0">第一句高亮和第二句紧邻高亮</p>`;
    const marginRail = document.createElement("aside");
    // Simulate stage having 44px top padding: rail top is at viewport y=44
    marginRail.getBoundingClientRect = () =>
      ({ top: 44, left: 700, width: 248, height: 800, right: 948, bottom: 844, x: 700, y: 44, toJSON: () => ({}) } as DOMRect);

    const h1 = makeHighlight({ id: "h1", quote: "第一句高亮", note: "批注一" });
    const h2 = makeHighlight({ id: "h2", quote: "第二句紧邻高亮", note: "批注二" });
    const { resolved } = applyCssHighlights(root, [h1, h2]);

    for (const entry of resolved) {
      entry.range.getBoundingClientRect = () =>
        ({ top: 144.5, left: 20, right: 120, bottom: 164.5, width: 100, height: 20, x: 20, y: 144.5, toJSON: () => ({}) } as DOMRect);
    }

    const positions = computeMarginNotePositions(
      resolved,
      marginRail,
      new Map([
        ["h1", 80],
        ["h2", 80],
      ]),
      12
    );

    expect(positions).toHaveLength(2);
    // 144.5 - 44 = 100.5 exact (zero 44px drift!)
    expect(positions[0].top).toBe(100.5);
    expect(positions[1].top).toBe(192.5);
  });

  it("keeps UTF-16 highlight offsets and restoration strictly identical before and after inline image caching (P1-4/P1-3)", () => {
    const imgUrl = "https://example.com/inline-diagram.png";
    const md = `前段核心文字 ![系统架构图](${imgUrl}) 后段关键结论。`;
    const cachedMediaMap = {
      [imgUrl]: {
        sha256: "b".repeat(64),
        originalUrl: imgUrl,
        mimeType: "image/png",
        width: 800,
        height: 400,
        previewUrl: `kuu-media://localhost/preview/${"b".repeat(64)}`,
        originalLocalUrl: `kuu-media://localhost/original/${"b".repeat(64)}`,
        picgoUrl: null,
      },
    };

    const renderedUncached = renderArticleMarkdown(md, {});
    const renderedCached = renderArticleMarkdown(md, cachedMediaMap);

    const rootUncached = document.createElement("div");
    rootUncached.innerHTML = renderedUncached.html;
    document.body.appendChild(rootUncached);

    const rootCached = document.createElement("div");
    rootCached.innerHTML = renderedCached.html;
    document.body.appendChild(rootCached);

    const origGetRect = Range.prototype.getBoundingClientRect;
    Range.prototype.getBoundingClientRect = () =>
      ({
        left: 20,
        top: 40,
        right: 120,
        bottom: 60,
        width: 100,
        height: 20,
        x: 20,
        y: 40,
        toJSON: () => ({}),
      }) as DOMRect;

    try {
      const pUncached = rootUncached.querySelector('[data-p-idx="0"]')!;
      const pCached = rootCached.querySelector('[data-p-idx="0"]')!;

      // Placeholder must introduce strictly zero text nodes so paragraph text is byte-identical
      const placeholder = pUncached.querySelector(".kuu-img-placeholder")!;
      expect(placeholder).not.toBeNull();
      expect(placeholder.textContent).toBe("");
      expect(placeholder.childNodes).toHaveLength(0);
      expect(pCached.querySelector("img.kuu-img")).not.toBeNull();
      expect(pUncached.textContent).toBe(pCached.textContent);

      const getTextNodes = (el: Element): Text[] => {
        const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
        const nodes: Text[] = [];
        let cur = walker.nextNode();
        while (cur) {
          nodes.push(cur as Text);
          cur = walker.nextNode();
        }
        return nodes;
      };

      const captureRange = (
        root: Element,
        startNode: Text,
        startOff: number,
        endNode: Text,
        endOff: number
      ) => {
        const r = document.createRange();
        r.setStart(startNode, startOff);
        r.setEnd(endNode, endOff);
        const sel = window.getSelection()!;
        sel.removeAllRanges();
        sel.addRange(r);
        return captureSelectionAnchor(root)!;
      };

      const uTexts = getTextNodes(pUncached);
      const cTexts = getTextNodes(pCached);
      expect(uTexts).toHaveLength(2);
      expect(cTexts).toHaveLength(2);

      // 1. Before-image selection ("前段核心文字")
      const uBefore = captureRange(rootUncached, uTexts[0], 0, uTexts[0], 6);
      const cBefore = captureRange(rootCached, cTexts[0], 0, cTexts[0], 6);
      expect(uBefore).toEqual(cBefore);

      // 2. After-image selection ("后段关键结论")
      const uAfter = captureRange(rootUncached, uTexts[1], 1, uTexts[1], 7);
      const cAfter = captureRange(rootCached, cTexts[1], 1, cTexts[1], 7);
      expect(uAfter).toEqual(cAfter);

      // 3. Cross-image selection (spanning from "核心文字" across image/placeholder into "后段关键")
      const uCross = captureRange(rootUncached, uTexts[0], 2, uTexts[1], 5);
      const cCross = captureRange(rootCached, cTexts[0], 2, cTexts[1], 5);
      expect(uCross).toEqual(cCross);

      const highlights: HighlightItem[] = [
        makeHighlight({
          id: "hl-before",
          quote: uBefore.quote,
          prefix: uBefore.prefix,
          suffix: uBefore.suffix,
          paragraphIndex: uBefore.paragraphIndex,
          endParagraphIndex: uBefore.endParagraphIndex,
          startOffset: uBefore.startOffset,
          endOffset: uBefore.endOffset,
        }),
        makeHighlight({
          id: "hl-after",
          quote: uAfter.quote,
          prefix: uAfter.prefix,
          suffix: uAfter.suffix,
          paragraphIndex: uAfter.paragraphIndex,
          endParagraphIndex: uAfter.endParagraphIndex,
          startOffset: uAfter.startOffset,
          endOffset: uAfter.endOffset,
        }),
        makeHighlight({
          id: "hl-cross",
          quote: uCross.quote,
          prefix: uCross.prefix,
          suffix: uCross.suffix,
          paragraphIndex: uCross.paragraphIndex,
          endParagraphIndex: uCross.endParagraphIndex,
          startOffset: uCross.startOffset,
          endOffset: uCross.endOffset,
        }),
      ];

      // Restoring all three highlights in BOTH uncached and cached DOM yields identical offsets & text
      const resUncached = applyCssHighlights(rootUncached, highlights).resolved;
      const resCached = applyCssHighlights(rootCached, highlights).resolved;
      expect(resUncached).toHaveLength(3);
      expect(resCached).toHaveLength(3);

      for (const id of ["hl-before", "hl-after", "hl-cross"]) {
        const u = resUncached.find((r) => r.highlight.id === id)!;
        const c = resCached.find((r) => r.highlight.id === id)!;
        expect(u.paragraphIndex).toBe(c.paragraphIndex);
        expect(u.endParagraphIndex).toBe(c.endParagraphIndex);
        expect(u.startOffset).toBe(c.startOffset);
        expect(u.endOffset).toBe(c.endOffset);
        expect(u.range.toString()).toBe(c.range.toString());
      }
    } finally {
      window.getSelection()?.removeAllRanges();
      if (origGetRect) {
        Range.prototype.getBoundingClientRect = origGetRect;
      } else {
        delete (Range.prototype as unknown as { getBoundingClientRect?: unknown })
          .getBoundingClientRect;
      }
      rootUncached.remove();
      rootCached.remove();
    }
  });
});
