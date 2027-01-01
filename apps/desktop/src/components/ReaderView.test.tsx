// @vitest-environment jsdom
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  DEFAULT_READER_SETTINGS,
  type ArticleDetail,
  type CreateHighlightInput,
  type FullTextFetchResult,
  type HighlightItem,
} from "@kuu/shared";
import { ReaderView, type ReaderBenchmarkBridge } from "./ReaderView.js";

class MockResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}

function makeArticle(id = "art-1", overrides: Partial<ArticleDetail> = {}): ArticleDetail {
  return {
    trashGeneration: "0",
    id,
    canonicalUrl: `https://kuu.local/${id}`,
    originalUrl: `https://kuu.local/${id}`,
    title: "测试文章",
    displayTitle: "测试文章",
    author: "Kuu",
    siteName: "kuu.local",
    publishedAt: "2026-12-27",
    clippedAt: 1000,
    updatedAt: 1000,
    status: "inbox",
    sourceType: "manual",
    excerpt: "测试摘要",
    displayExcerpt: "测试摘要",
    wordCount: 50,
    readingTimeMin: 1,
    tags: [],
    leadImageHash: null,
    isStarred: false,
    scrollProgress: 0,
    highlightCount: 0,
    contentMarkdown: "第一句包含本地优先阅读器与批注交互验证。",
    contentHtml: "",
    contentRevision: 1,
    mediaMap: {},
    obsidianArticlePath: null,
    obsidianNotesPath: null,
    obsidianSyncedAt: null,
    ...overrides,
  };
}

function makeHighlight(overrides: Partial<HighlightItem>): HighlightItem {
  return {
    trashGeneration: "0",
    id: "hl-1",
    articleDisplayTitle: "测试文章",
    articleId: "art-1",
    color: "amber",
    quote: "本地优先阅读器",
    prefix: "",
    suffix: "",
    paragraphIndex: 0,
    endParagraphIndex: 0,
    startOffset: 5,
    endOffset: 12,
    note: "",
    tags: [],
    createdAt: 1000,
    updatedAt: 1000,
    ...overrides,
  };
}

function selectTextInBlock(el: Element, start: number, end: number) {
  const textNode = el.firstChild as Text;
  const range = document.createRange();
  range.setStart(textNode, start);
  range.setEnd(textNode, end);
  range.getBoundingClientRect = () =>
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
  const sel = window.getSelection()!;
  sel.removeAllRanges();
  sel.addRange(range);
}

describe("ReaderView async highlight & selection invariants", () => {
  let container: HTMLDivElement;
  let root: Root;
  let layers: Map<string, Set<Range>>;
  let origRangeGetBoundingClientRect: typeof Range.prototype.getBoundingClientRect | undefined;

  beforeEach(() => {
    layers = new Map();
    vi.stubGlobal("CSS", { highlights: layers });
    vi.stubGlobal("Highlight", class extends Set<Range> {
      constructor(...ranges: Range[]) {
        super(ranges);
      }
    });
    (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT =
      true;
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = MockResizeObserver;
    origRangeGetBoundingClientRect = Range.prototype.getBoundingClientRect;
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
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    Reflect.deleteProperty(navigator, "clipboard");
    act(() => {
      root.unmount();
    });
    container.remove();
    vi.unstubAllGlobals();
    window.getSelection()?.removeAllRanges();
    if (origRangeGetBoundingClientRect) {
      Range.prototype.getBoundingClientRect = origRangeGetBoundingClientRect;
    } else {
      delete (Range.prototype as unknown as { getBoundingClientRect?: unknown })
        .getBoundingClientRect;
    }
  });

  describe("temporary highlight overlay", () => {
    beforeEach(() => {
      vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) => {
        cb(performance.now());
        return 1;
      });
      const original = Object.getOwnPropertyDescriptor(Range.prototype, "getClientRects");
      Object.defineProperty(Range.prototype, "getClientRects", {
        configurable: true,
        value(this: Range) {
          return [this.getBoundingClientRect()];
        },
      });
      return () => {
        if (original) Object.defineProperty(Range.prototype, "getClientRects", original);
        else Reflect.deleteProperty(Range.prototype, "getClientRects");
      };
    });

    function renderReader(
      initial: HighlightItem[] = [],
      hooks: { beforeUpdate?: () => Promise<void>; beforeCreate?: () => Promise<void>; article?: ArticleDetail } = {}
    ) {
      const article = hooks.article ?? makeArticle();
      function Reader() {
        const [highlights, setHighlights] = useState(initial);
        return (
          <ReaderView
            article={article}
            highlights={highlights}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={async (input) => {
              await hooks.beforeCreate?.();
              const created = makeHighlight({ ...input, id: "hl-created" });
              setHighlights((items) => [...items, created]);
              return created;
            }}
            onUpdateHighlight={async (id, patch) => {
              await hooks.beforeUpdate?.();
              setHighlights((items) => items.map((h) => (h.id === id ? { ...h, ...patch } : h)));
            }}
            onDeleteHighlight={async (id) => {
              setHighlights((items) => items.filter((h) => h.id !== id));
              return true;
            }}
          />
        );
      }
      act(() => root.render(<Reader />));
      return container.querySelector('[data-p-idx="0"]')!;
    }

    function selectQuote(p: Element, start = 5, end = 12) {
      selectTextInBlock(p, start, end);
      expect(window.getSelection()?.isCollapsed).toBe(false);
      act(() => {
        p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
      });
    }

    function clickHighlight(p: Element) {
      act(() => {
        p.dispatchEvent(new MouseEvent("click", { bubbles: true, clientX: 110, clientY: 130 }));
      });
      expect(container.querySelector(".selection-popover")).not.toBeNull();
      expect(layers.has("kuu-hl-active")).toBe(true);
    }

    function expectFinalState(color: HighlightItem["color"]) {
      expect(layers.has(`kuu-hl-${color}`)).toBe(true);
      expect(layers.has("kuu-hl-active")).toBe(false);
      expect(container.querySelector(".selection-popover, .modal-card, .margin-card.active")).toBeNull();
      // Focusing the note textarea can leave a collapsed caret after dismissal.
      expect(window.getSelection()?.isCollapsed).toBe(true);
    }

    function layerQuotes(name: string) {
      return Array.from(layers.get(`kuu-hl-${name}`) ?? [], (range) => range.toString());
    }

    it("uses only the raw title for H1 removal and keeps local notes free of source links", () => {
      renderReader([], { article: makeArticle("local", {
        title: "无标题文章", displayTitle: "首段标题", contentMarkdown: "# 首段标题\n\n段落",
        originalUrl: "https://notes.kuu.local/123456789", publishedAt: null, status: "archive",
      }) });
      expect(container.querySelector(".article-title")?.textContent).toBe("首段标题");
      expect(container.querySelector(".kuu-prose h1")?.textContent).toBe("首段标题");
      expect(container.querySelector(".article-byline a")).toBeNull();
      expect(container.querySelector(".article-byline")?.textContent).toContain("剪存于");
      expect(container.querySelector('.reader-topbar .active[title="移回暂存箱"]')).not.toBeNull();
      const toc = container.querySelector<HTMLButtonElement>('[title="大纲目录"]')!;
      expect(toc.disabled).toBe(false);
      expect(container.querySelector(".toc-heading-btn")).toBeNull();
      act(() => toc.click());
      expect(container.querySelector(".toc-heading-btn")).not.toBeNull();
    });

    it("keeps selection on clipboard rejection and includes notes only for exact resolved offsets", async () => {
      const writeText = vi.fn().mockRejectedValueOnce(new Error("denied")).mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      const p = renderReader([makeHighlight({ note: "精确批注" })]);
      const copy = () => container.querySelector<HTMLButtonElement>('[title="复制 Markdown 引用"]')!.click();
      selectQuote(p);
      await act(async () => copy());
      expect(container.textContent).toContain("复制失败");
      expect(window.getSelection()?.toString()).toBe("本地优先阅读器");
      expect(writeText.mock.calls[0][0]).toContain("精确批注");
      await act(async () => copy());
      expectFinalState("amber");
      selectQuote(p, 6, 12);
      await act(async () => copy());
      expect(writeText.mock.calls[2][0]).not.toContain("精确批注");
    });

    it("copies into an unnumbered h5 without attaching the preceding private note", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      const article = makeArticle("art-1", { contentMarkdown: "正文甲乙\n\n##### 下一节" });
      const p = renderReader([makeHighlight({
        quote: "甲乙", startOffset: 2, endOffset: 4, note: "私人批注",
      })], { article });
      const heading = container.querySelector(".kuu-prose h5")!;
      expect(heading.hasAttribute("data-p-idx")).toBe(false);
      const copy = () => container.querySelector<HTMLButtonElement>('[title="复制 Markdown 引用"]')!.click();
      selectTextInBlock(p, 2, 4);
      window.getSelection()!.getRangeAt(0).setEnd(heading.firstChild!, 1);
      act(() => { heading.dispatchEvent(new MouseEvent("mouseup", { bubbles: true })); });
      await act(async () => copy());
      const expanded = writeText.mock.calls[0][0];
      expect(expanded).toMatch(/甲乙[\s>]*下/);
      expect(expanded).toContain("测试文章");
      expect(expanded).not.toContain("私人批注");

      selectQuote(p, 2, 4);
      await act(async () => copy());
      expect(writeText.mock.calls[1][0]).toContain("批注：私人批注");
    });

    it("omits the note after extending the live selection backwards into an unnumbered h6", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      const article = makeArticle("art-1", { contentMarkdown: "###### 上一节\n\n甲乙正文" });
      const p = renderReader([makeHighlight({
        quote: "甲乙", startOffset: 0, endOffset: 2, note: "私人批注",
      })], { article });
      selectQuote(p, 0, 2);
      const heading = container.querySelector(".kuu-prose h6")!;
      window.getSelection()!.setBaseAndExtent(p.firstChild!, 2, heading.firstChild!, 0);
      await act(async () => container.querySelector<HTMLButtonElement>('[title="复制 Markdown 引用"]')!.click());
      const copied = writeText.mock.calls[0][0];
      expect(copied).toMatch(/上一节[\s>]*甲乙/);
      expect(copied).toContain("测试文章");
      expect(copied).not.toContain("私人批注");
    });

    it("resolves prose child boundaries and checks the live highlight text before copying notes", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      const article = makeArticle("art-1", { contentMarkdown: "甲乙\n\n##### 下一节" });
      const p = renderReader([makeHighlight({
        quote: "甲乙", startOffset: 0, endOffset: 2, note: "私人批注",
      })], { article });
      const copy = () => container.querySelector<HTMLButtonElement>('[title="复制 Markdown 引用"]')!.click();
      selectQuote(p, 0, 2);
      window.getSelection()!.getRangeAt(0).selectNode(p);
      await act(async () => copy());
      expect(writeText.mock.calls[0][0]).toContain("私人批注");

      selectQuote(p, 0, 2);
      window.getSelection()!.getRangeAt(0).setEndAfter(container.querySelector(".kuu-prose h5")!);
      await act(async () => copy());
      expect(writeText.mock.calls[1][0]).toContain("下一节");
      expect(writeText.mock.calls[1][0]).not.toContain("私人批注");

      // A live DOM range can drift independently of the cached offsets.
      selectQuote(p, 0, 2);
      const [resolved] = layers.get("kuu-hl-amber")!;
      resolved.setEnd(p.firstChild!, 1);
      await act(async () => copy());
      expect(writeText.mock.calls[2][0]).toContain("甲乙");
      expect(writeText.mock.calls[2][0]).not.toContain("私人批注");
    });

    it("omits private notes when two restored highlights match the exact same range", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      selectQuote(renderReader([
        makeHighlight({ id: "first", note: "私人甲" }),
        makeHighlight({ id: "second", note: "私人乙" }),
      ]));
      await act(async () => container.querySelector<HTMLButtonElement>('[title="复制 Markdown 引用"]')!.click());
      const copied = writeText.mock.calls[0][0];
      expect(copied).toContain("本地优先阅读器");
      expect(copied).toContain("测试文章");
      expect(copied).not.toMatch(/私人|批注/);
    });

    it("omits both private notes when copying a clicked ambiguous highlight", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      clickHighlight(renderReader([
        makeHighlight({ id: "first", note: "私人甲" }),
        makeHighlight({ id: "second", note: "私人乙" }),
      ]));
      await act(async () => container.querySelector<HTMLButtonElement>('[title="复制 Markdown 引用"]')!.click());
      const copied = writeText.mock.calls[0][0];
      expect(copied).toContain("本地优先阅读器");
      expect(copied).toContain("测试文章");
      expect(copied).not.toMatch(/私人|批注/);
    });

    it("copies the current keyboard selection without a stale whole-highlight note", async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      selectQuote(renderReader([makeHighlight({ note: "私人批注" })]));
      const range = window.getSelection()!.getRangeAt(0);
      range.setEnd(range.endContainer, range.endOffset - 1);
      await act(async () => container.querySelector<HTMLButtonElement>('[title="复制 Markdown 引用"]')!.click());
      expect(writeText.mock.calls[0][0]).toContain("本地优先阅读");
      expect(writeText.mock.calls[0][0]).not.toMatch(/阅读器|私人|批注/);
    });

    it("preserves a live range adjusted by keyboard during clipboard writes", async () => {
      let done!: () => void;
      const writeText = vi.fn(() => new Promise<void>((resolve) => { done = resolve; }));
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      selectQuote(renderReader());
      act(() => container.querySelector<HTMLButtonElement>('[title="复制 Markdown 引用"]')!.click());
      const range = window.getSelection()!.getRangeAt(0);
      range.setEnd(range.endContainer, range.endOffset - 1);
      await act(async () => done());
      expect(window.getSelection()?.toString()).toBe("本地优先阅读");
    });

    it("keeps a legacy manual link inert in prose and explains the installed Kai font", () => {
      const originalUrl = "https://NOTES.kuu.local./12345/?utm_source=x";
      renderReader([], { article: makeArticle("legacy", { originalUrl,
        contentMarkdown: "[内部](" + originalUrl + ") [外部](https://example.org/)" }) });
      expect(container.querySelector(".article-byline a")).toBeNull();
      expect(Array.from(container.querySelectorAll(".kuu-prose a[href]"), (a) => a.textContent)).toEqual(["外部"]);
      act(() => container.querySelector<HTMLButtonElement>('[title="纸张与排版设置"]')!.click());
      expect(container.querySelector('[title*="优先使用已安装的霞鹜文楷"]')).not.toBeNull();
    });

    it("synchronizes the dim threshold across renders and restores wide margin notes", () => {
      let resize!: () => void;
      const media = { matches: true, addEventListener: (_: string, cb: () => void) => { resize = cb; }, removeEventListener: vi.fn() };
      vi.stubGlobal("matchMedia", vi.fn().mockReturnValue(media));
      renderReader([makeHighlight({ note: "已有批注" })]);
      expect(window.matchMedia).toHaveBeenCalledWith("(max-width: 1180px)");
      const scroll = container.querySelector(".reader-scroll-container")!;
      const topbar = container.querySelector(".reader-topbar")!;
      const move = (top: number) => act(() => { scroll.scrollTop = top; scroll.dispatchEvent(new Event("scroll")); });
      move(192);
      expect(topbar.classList.contains("dimmed")).toBe(false);
      move(193);
      act(() => container.querySelector<HTMLButtonElement>('[title="纸张与排版设置"]')!.click());
      expect(topbar.classList.contains("dimmed")).toBe(true);
      const toggle = Array.from(container.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')).at(-1)!;
      expect(toggle.disabled && !toggle.checked).toBe(true);
      expect(container.querySelector(".margin-rail")).toBeNull();
      act(() => { media.matches = false; resize(); });
      expect(!toggle.disabled && toggle.checked).toBe(true);
      expect(container.querySelector(".margin-rail")).not.toBeNull();
      move(0);
      expect(topbar.classList.contains("dimmed")).toBe(false);
    });

    it.each(["scroll", "Escape"])("clears a real prose range on %s", (action) => {
      selectQuote(renderReader([makeHighlight({})]));
      expect(container.querySelector(".selection-popover")).not.toBeNull();
      act(() => {
        if (action === "scroll") {
          container.querySelector(".reader-scroll-container")!.dispatchEvent(new Event("scroll"));
        } else {
          window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
        }
      });
      expectFinalState("amber");
      expect(window.getSelection()?.rangeCount).toBe(0);
    });

    it("clears native selection on right-click takeover and moves the exact quote to its new layer", async () => {
      const p = renderReader([makeHighlight({})]);
      selectQuote(p, 0, 5);
      act(() => {
        p.dispatchEvent(new MouseEvent("contextmenu", {
          bubbles: true, button: 2, clientX: 110, clientY: 130,
        }));
      });
      expect(window.getSelection()?.rangeCount).toBe(0);
      expect(layerQuotes("active")).toEqual(["本地优先阅读器"]);
      expect(layerQuotes("amber")).toEqual(["本地优先阅读器"]);
      // A native range can reappear without mouseup while the toolbar is still open.
      selectTextInBlock(p, 5, 12);
      await act(async () => container.querySelector<HTMLButtonElement>(".swatch-sky")!.click());
      expectFinalState("sky");
      expect(window.getSelection()?.rangeCount).toBe(0);
      expect(layerQuotes("amber")).toEqual([]);
      expect(layerQuotes("sky")).toEqual(["本地优先阅读器"]);
    });

    it("dismisses the selection popover on card edit and preserves the textarea selection", async () => {
      selectQuote(renderReader([makeHighlight({ note: "已有批注" })]), 0, 5);
      act(() => container.querySelector<HTMLElement>(".margin-card")!.click());
      expect(container.querySelector(".selection-popover")).toBeNull();
      expect(window.getSelection()?.isCollapsed).toBe(true);
      const textarea = container.querySelector("textarea")!;
      textarea.setSelectionRange(1, 3);
      await act(async () => {
        container.querySelector(".reader-scroll-container")!.dispatchEvent(new Event("scroll"));
        container.querySelector<HTMLButtonElement>(".modal-card .swatch-sky")!.click();
      });
      expect([textarea.selectionStart, textarea.selectionEnd]).toEqual([1, 3]);
      expect(layerQuotes("active")).toEqual(["本地优先阅读器"]);
      expect(container.querySelector("textarea")).toBe(textarea);
    });

    it("leaves a non-collapsed range outside the prose untouched on dismissal", () => {
      selectQuote(renderReader([makeHighlight({ note: "已有批注" })]));
      selectTextInBlock(container.querySelector(".margin-card-note")!, 0, 2);
      act(() => {
        window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
      });
      expect(container.querySelector(".selection-popover")).toBeNull();
      expect(window.getSelection()?.toString()).toBe("已有");
    });

    it("retains the original color and toolbar on a failed recolor and allows retry", async () => {
      const beforeUpdate = vi.fn<() => Promise<void>>()
        .mockRejectedValueOnce(new Error("保存失败"))
        .mockResolvedValueOnce(undefined);
      clickHighlight(renderReader([makeHighlight({})], { beforeUpdate }));
      const swatch = container.querySelector<HTMLButtonElement>(".selection-popover .swatch-sky")!;
      await act(async () => swatch.click());
      expect(layerQuotes("amber")).toEqual(["本地优先阅读器"]);
      expect(layerQuotes("sky")).toEqual([]);
      expect(layerQuotes("active")).toEqual(["本地优先阅读器"]);
      expect(container.querySelector(".selection-popover .swatch-sky")).toBe(swatch);
      await act(async () => swatch.click());
      expectFinalState("sky");
    });

    it.each(["editor", "toolbar", "selection"])("clears the highlight after deletion via %s", async (source) => {
      const p = renderReader([makeHighlight({ note: "已有批注" })]);
      if (source === "editor") {
        act(() => container.querySelector<HTMLElement>(".margin-card")!.click());
      } else if (source === "toolbar") {
        clickHighlight(p);
      } else {
        selectQuote(p);
      }
      expect(layers.has("kuu-hl-active")).toBe(source !== "selection");
      const selector = source === "editor" ? ".modal-card button" : ".selection-popover button";
      const remove = Array.from(container.querySelectorAll<HTMLButtonElement>(selector))
        .find((button) => button.textContent?.includes("删除"))!;
      await act(async () => remove.click());
      expect(layers.has("kuu-hl-active")).toBe(false);
      expect(layers.has("kuu-hl-amber")).toBe(false);
      expect(container.querySelector(".selection-popover, .modal-card, .margin-card")).toBeNull();
      expect(window.getSelection()?.isCollapsed).toBe(true);
    });

    it.each(["selection", "toolbar"])("does not let a late note creation replace a newer %s", async (next) => {
      let finish!: () => void;
      const pending = new Promise<void>((resolve) => {
        finish = resolve;
      });
      const p = renderReader([makeHighlight({})], { beforeCreate: () => pending });
      selectQuote(p, 0, 5);
      act(() => container.querySelector<HTMLButtonElement>('[title="高亮并写批注"]')!.click());
      if (next === "selection") {
        selectQuote(p, 12, 16);
      } else {
        window.getSelection()!.removeAllRanges();
        clickHighlight(p);
      }
      await act(async () => finish());
      expect(layerQuotes("amber")).toContain("第一句包含");
      expect(container.querySelector(".modal-card")).toBeNull();
      expect(container.querySelectorAll(".selection-popover")).toHaveLength(1);
      if (next === "selection") {
        expect(window.getSelection()?.toString()).toBe(p.textContent!.slice(12, 16));
        expect(container.querySelector('[title="高亮并写批注"]')).not.toBeNull();
        expect(layers.has("kuu-hl-active")).toBe(false);
      } else {
        expect(layerQuotes("active")).toEqual(["本地优先阅读器"]);
        expect(container.querySelector('[title="切换颜色 (sky)"]')).not.toBeNull();
      }
    });

    it("shows the chosen color immediately after quick highlight and overlap recoloring", async () => {
      const p = renderReader();
      for (const color of ["sage", "sky"] as const) {
        selectQuote(p);
        const swatch = container.querySelector<HTMLButtonElement>(`.swatch-${color}`)!;
        await act(async () => swatch.click());
        expectFinalState(color);
        expect(window.getSelection()?.rangeCount).toBe(0);
      }
    });

    it("saves a selection note and immediately shows the final highlight and inactive card", async () => {
      selectQuote(renderReader());
      const addNote = container.querySelector<HTMLButtonElement>('[title="高亮并写批注"]')!;
      await act(async () => addNote.click());
      act(() => {
        container.querySelector(".reader-scroll-container")!.dispatchEvent(new Event("scroll"));
      });
      expect(layers.has("kuu-hl-active")).toBe(true);
      const textarea = container.querySelector("textarea")!;
      act(() => {
        const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
        setValue.call(textarea, "想法");
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });
      await act(async () => container.querySelector<HTMLButtonElement>(".modal-card .primary")!.click());
      expect(container.querySelector(".margin-card-note")?.textContent).toBe("想法");
      expectFinalState("amber");
    });

    it.each(["cancel", "Escape", "X", "backdrop"])("clears the note overlay on %s", (action) => {
      renderReader([makeHighlight({ note: "已有批注" })]);
      act(() => container.querySelector<HTMLElement>(".margin-card")!.click());
      expect(layers.has("kuu-hl-active")).toBe(true);
      expect(container.querySelector(".margin-card.active")).not.toBeNull();
      act(() => {
        if (action === "Escape") window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
        else if (action === "cancel") {
          const buttons = container.querySelectorAll<HTMLButtonElement>(".modal-card button");
          Array.from(buttons).find((b) => b.textContent === "取消")!.click();
        } else {
          const selector = action === "X" ? ".modal-header button" : ".modal-backdrop";
          container.querySelector<HTMLElement>(selector)!.click();
        }
      });
      expectFinalState("amber");
    });

    it.each(["color", "scroll", "copy"])("dismisses the clicked toolbar and overlay on %s", async (action) => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
      clickHighlight(renderReader([makeHighlight({ note: "已有批注" })]));
      await act(async () => {
        if (action === "scroll") {
          container.querySelector(".reader-scroll-container")!.dispatchEvent(new Event("scroll"));
        } else {
          const selector = action === "copy" ? '[title="复制 Markdown 引用"]' : ".swatch-sky";
          container.querySelector<HTMLButtonElement>(selector)!.click();
        }
      });
      if (action === "copy") expect(writeText).toHaveBeenCalledWith(expect.stringContaining("批注：已有批注"));
      expectFinalState(action === "color" ? "sky" : "amber");
    });

    it("does not dismiss a reopened toolbar when an earlier color update completes", async () => {
      let finish!: () => void;
      const pending = new Promise<void>((resolve) => {
        finish = resolve;
      });
      const p = renderReader([makeHighlight({})], { beforeUpdate: () => pending });
      clickHighlight(p);
      act(() => container.querySelector<HTMLButtonElement>(".swatch-sky")!.click());
      clickHighlight(p);
      await act(async () => finish());
      expect(layers.has("kuu-hl-sky")).toBe(true);
      expect(layers.has("kuu-hl-active")).toBe(true);
      expect(container.querySelector(".selection-popover")).not.toBeNull();
    });
  });

  it("re-evaluates selection overlap from 1 -> 2 when a second highlight arrives so ambiguous delete is never offered", () => {
    const article = makeArticle("art-1");
    const h1 = makeHighlight({
      id: "hl-1",
      quote: "本地优先阅读器",
      startOffset: 5,
      endOffset: 12,
    });
    const h2 = makeHighlight({
      id: "hl-2",
      quote: "包含本地优先阅读器与批注",
      startOffset: 3,
      endOffset: 15,
      createdAt: 2000,
    });
    const onDelete = vi.fn(async () => true);

    const renderWith = (hls: HighlightItem[]) => {
      act(() => {
        root.render(
          <ReaderView
            article={article}
            highlights={hls}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={async () => h1}
            onUpdateHighlight={async () => {}}
            onDeleteHighlight={onDelete}
          />
        );
      });
    };

    renderWith([h1]);

    const p = container.querySelector('[data-p-idx="0"]')!;
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });

    // Initially exactly 1 overlapping highlight -> 1-click delete button is shown
    expect(container.textContent).toContain("删除高亮");
    expect(container.textContent).not.toContain("2 条重叠");

    // A second overlapping highlight arrives asynchronously while selection stays open
    renderWith([h1, h2]);

    // Overlap state updates synchronously after layout resolution: 1-click delete button is replaced with ambiguity hint
    expect(container.textContent).not.toContain("删除高亮");
    expect(container.textContent).toContain("2 条重叠");
    expect(onDelete).not.toHaveBeenCalled();
  });

  it.each(["quick", "with note"])("preserves a newer editor when highlight creation resolves late (%s)", async (mode) => {
    const article = makeArticle("art-1");
    const existingWithNote = makeHighlight({
      id: "hl-existing",
      quote: "本地优先阅读器",
      note: "已有批注",
      startOffset: 5,
      endOffset: 12,
    });

    let resolveLateCreate!: (item: HighlightItem) => void;
    const onCreateHighlight = vi.fn(
      (_input: CreateHighlightInput) =>
        new Promise<HighlightItem>((resolve) => {
          resolveLateCreate = resolve;
        })
    );

    // Override RAF so MarginNoteCard renders synchronously for clicking
    const origRaf = window.requestAnimationFrame;
    window.requestAnimationFrame = (cb) => {
      cb(performance.now());
      return 1;
    };

    try {
      act(() => {
        root.render(
          <ReaderView
            article={article}
            highlights={[existingWithNote]}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={onCreateHighlight}
            onUpdateHighlight={async () => {}}
            onDeleteHighlight={async () => true}
          />
        );
      });

      const p = container.querySelector('[data-p-idx="0"]')!;
      selectTextInBlock(p, 0, 5);
      act(() => {
        p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
      });

      const selector = mode === "quick" ? ".swatch-sky" : 'button[title="高亮并写批注"]';
      const createBtn = container.querySelector<HTMLButtonElement>(selector)!;
      act(() => {
        createBtn.click();
      });
      expect(onCreateHighlight).toHaveBeenCalledTimes(1);

      // Before createHighlight returns, user opens existing margin card and starts typing a draft
      const card = container.querySelector(".margin-card") as HTMLElement;
      expect(card).not.toBeNull();
      act(() => {
        card.click();
      });

      const textarea = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      expect(textarea).not.toBeNull();
      expect(textarea.value).toBe("已有批注");

      // Simulate user typing into active editor using React native setter
      const nativeSetter = Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value"
      )!.set!;
      act(() => {
        nativeSetter.call(textarea, "用户正在输入的重要草稿");
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });
      expect(textarea.value).toBe("用户正在输入的重要草稿");

      // Now the earlier createHighlight resolves late!
      await act(async () => {
        resolveLateCreate(
          makeHighlight({
            id: "hl-late-created",
            quote: "第一句包含",
            startOffset: 0,
            endOffset: 5,
            note: "",
          })
        );
        await Promise.resolve();
      });

      // Active editor MUST still be the user's card with their unsaved draft intact!
      const textareaAfter = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      expect(textareaAfter).not.toBeNull();
      expect(textareaAfter.value).toBe("用户正在输入的重要草稿");
      expect(layers.has("kuu-hl-active")).toBe(true);
      expect(container.querySelector(".margin-card.active")).not.toBeNull();
    } finally {
      window.requestAnimationFrame = origRaf;
    }
  });

  it("keeps editor open with newer draft if user continues typing while Save is in flight", async () => {
    const article = makeArticle("art-1");
    const existingWithNote = makeHighlight({
      id: "hl-note-race",
      quote: "本地优先阅读器",
      note: "初始批注",
      startOffset: 5,
      endOffset: 12,
    });

    let resolveSave!: () => void;
    const onUpdateHighlight = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          resolveSave = resolve;
        })
    );

    const origRaf = window.requestAnimationFrame;
    window.requestAnimationFrame = (cb) => {
      cb(performance.now());
      return 1;
    };

    try {
      act(() => {
        root.render(
          <ReaderView
            article={article}
            highlights={[existingWithNote]}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={async () => existingWithNote}
            onUpdateHighlight={onUpdateHighlight}
            onDeleteHighlight={async () => true}
          />
        );
      });

      const card = container.querySelector(".margin-card") as HTMLElement;
      act(() => {
        card.click();
      });

      const textarea = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      const nativeSetter = Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value"
      )!.set!;

      act(() => {
        nativeSetter.call(textarea, "第一版");
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });

      const saveBtn = Array.from(container.querySelectorAll(".modal-card button")).find((b) =>
        b.textContent?.includes("保存批注")
      ) as HTMLButtonElement;
      act(() => {
        saveBtn.click();
      });
      expect(onUpdateHighlight).toHaveBeenCalledWith("hl-note-race", { note: "第一版" });

      // While first Save is still in flight, user keeps typing additional thoughts
      act(() => {
        nativeSetter.call(textarea, "第一版，补充内容");
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });

      // Now first Save resolves!
      await act(async () => {
        resolveSave();
        await Promise.resolve();
      });

      // Editor MUST remain open and preserve "第一版，补充内容" without losing keystrokes
      const textareaAfter = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      expect(textareaAfter).not.toBeNull();
      expect(textareaAfter.value).toBe("第一版，补充内容");
      expect(layers.has("kuu-hl-active")).toBe(true);
      expect(container.querySelector(".margin-card.active")).not.toBeNull();
    } finally {
      window.requestAnimationFrame = origRaf;
    }
  });

  it("invalidates stale selection popover immediately when same-ID article markdown content changes", () => {
    const articleV1 = makeArticle("art-1");
    const h1 = makeHighlight({
      id: "hl-v1",
      quote: "本地优先阅读器",
      startOffset: 5,
      endOffset: 12,
    });
    const onDelete = vi.fn(async () => true);

    const renderArticle = (art: ArticleDetail, hls: HighlightItem[]) => {
      act(() => {
        root.render(
          <ReaderView
            article={art}
            highlights={hls}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={async () => h1}
            onUpdateHighlight={async () => {}}
            onDeleteHighlight={onDelete}
          />
        );
      });
    };

    renderArticle(articleV1, [h1]);
    const p = container.querySelector('[data-p-idx="0"]')!;
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });
    expect(container.querySelector(".selection-popover")).not.toBeNull();

    // Same article ID re-clipped with brand-new markdown content
    const articleV2: ArticleDetail = {
      ...articleV1,
      contentMarkdown: "全新正文内容，与旧选区偏移完全无关。",
    };
    const hNew = makeHighlight({
      id: "hl-v2",
      quote: "全新正文内容",
      startOffset: 0,
      endOffset: 6,
    });
    renderArticle(articleV2, [hNew]);

    // Stale selection popover MUST be gone immediately
    expect(container.querySelector(".selection-popover")).toBeNull();
    expect(onDelete).not.toHaveBeenCalled();
  });

  it("resets savingNote cleanly after normal Save A so subsequent highlight-with-note B can be saved", async () => {
    const article = makeArticle("art-1");
    const hA = makeHighlight({
      id: "hl-a",
      quote: "本地优先阅读器",
      note: "旧批注 A",
      startOffset: 5,
      endOffset: 12,
    });
    const hB = makeHighlight({
      id: "hl-b",
      quote: "第一句包含",
      note: "",
      startOffset: 0,
      endOffset: 5,
    });

    let currentHighlights = [hA];
    const onUpdateHighlight = vi.fn(async () => {});
    const onCreateHighlight = vi.fn(async () => {
      currentHighlights = [...currentHighlights, hB];
      return hB;
    });

    const origRaf = window.requestAnimationFrame;
    window.requestAnimationFrame = (cb) => {
      cb(performance.now());
      return 1;
    };

    const renderCurrent = () => {
      act(() => {
        root.render(
          <ReaderView
            article={article}
            highlights={currentHighlights}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={onCreateHighlight}
            onUpdateHighlight={onUpdateHighlight}
            onDeleteHighlight={async () => true}
          />
        );
      });
    };

    try {
      renderCurrent();

      // 1. Normal save on A -> modal closes cleanly
      const cardA = container.querySelector(".margin-card") as HTMLElement;
      act(() => {
        cardA.click();
      });
      const saveBtnA = Array.from(container.querySelectorAll(".modal-card button")).find((b) =>
        b.textContent?.includes("保存批注")
      ) as HTMLButtonElement;
      await act(async () => {
        saveBtnA.click();
        await Promise.resolve();
      });
      expect(onUpdateHighlight).toHaveBeenCalledTimes(1);
      expect(container.querySelector(".modal-card")).toBeNull();

      // 2. Select text in same article and click "高亮并写批注" to create B
      const p = container.querySelector('[data-p-idx="0"]')!;
      selectTextInBlock(p, 0, 5);
      act(() => {
        p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
      });
      const noteBtn = container.querySelector('button[title="高亮并写批注"]') as HTMLButtonElement;
      await act(async () => {
        noteBtn.click();
        await Promise.resolve();
      });
      renderCurrent();

      // 3. B's modal opens with Save button ENABLED ("保存批注", NOT stuck on "保存中...") and saves cleanly
      const saveBtnB = Array.from(container.querySelectorAll(".modal-card button")).find((b) =>
        b.textContent?.includes("保存批注")
      ) as HTMLButtonElement;
      expect(saveBtnB).not.toBeUndefined();
      expect(saveBtnB.disabled).toBe(false);

      const textareaB = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      const nativeSetter = Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value"
      )!.set!;
      act(() => {
        nativeSetter.call(textareaB, "批注 B 内容");
        textareaB.dispatchEvent(new Event("input", { bubbles: true }));
      });
      await act(async () => {
        saveBtnB.click();
        await Promise.resolve();
      });
      expect(onUpdateHighlight).toHaveBeenLastCalledWith("hl-b", { note: "批注 B 内容" });
    } finally {
      window.requestAnimationFrame = origRaf;
    }
  });

  it("blocks opening stale editor or deleting a highlight in ReaderView while an external save is in flight for the same ID (P1-Y3)", () => {
    const article = makeArticle("art-1");
    const h = makeHighlight({
      id: "hl-shared-lock",
      quote: "本地优先阅读器",
      note: "旧批注",
      startOffset: 5,
      endOffset: 12,
    });
    const onDeleteHighlight = vi.fn(async () => true);

    const origRaf = window.requestAnimationFrame;
    window.requestAnimationFrame = (cb) => {
      cb(performance.now());
      return 1;
    };

    try {
      // While HighlightsView has an in-flight save for hl-shared-lock, ReaderView receives savingHighlightIds
      act(() => {
        root.render(
          <ReaderView
            article={article}
            highlights={[h]}
            savingHighlightIds={new Set(["hl-shared-lock"])}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={async () => h}
            onUpdateHighlight={async () => {}}
            onDeleteHighlight={onDeleteHighlight}
          />
        );
      });

      // Clicking margin card MUST NOT open modal with stale "旧批注", and delete button MUST be disabled!
      const card = container.querySelector(".margin-card") as HTMLElement;
      expect(card).not.toBeNull();
      const delBtn = card.querySelector(".margin-card-del") as HTMLButtonElement;
      expect(delBtn.disabled).toBe(true);

      act(() => {
        card.click();
      });
      expect(container.querySelector(".modal-card")).toBeNull();
      expect(container.textContent).toContain("正在保存批注");
      expect(onDeleteHighlight).not.toHaveBeenCalled();

      // Once external save resolves and updates highlight + clears savingHighlightIds, opening editor loads fresh note!
      const updated = { ...h, note: "高亮页已保存的最新批注" };
      act(() => {
        root.render(
          <ReaderView
            article={article}
            highlights={[updated]}
            savingHighlightIds={new Set()}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={async () => updated}
            onUpdateHighlight={async () => {}}
            onDeleteHighlight={onDeleteHighlight}
          />
        );
      });

      const cardAfter = container.querySelector(".margin-card") as HTMLElement;
      act(() => {
        cardAfter.click();
      });
      const ta = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      expect(ta).not.toBeNull();
      expect(ta.value).toBe("高亮页已保存的最新批注");
    } finally {
      window.requestAnimationFrame = origRaf;
    }
  });

  it("prioritizes external persistence error over temporary busy notice, auto-clears stale busy notice, dismisses only visible error, and shows error in empty state (P2-Z1)", () => {
    const article = makeArticle("art-1");
    const h = makeHighlight({
      id: "hl-err-prio",
      quote: "本地优先阅读器",
      note: "旧批注",
      startOffset: 5,
      endOffset: 12,
    });
    const onDismissExternalError = vi.fn();

    const origRaf = window.requestAnimationFrame;
    window.requestAnimationFrame = (cb) => {
      cb(performance.now());
      return 1;
    };

    try {
      const renderReader = (opts: {
        withArticle?: boolean;
        savingIds?: Set<string>;
        externalError?: string | null;
      }) => {
        act(() => {
          root.render(
            <ReaderView
              article={opts.withArticle === false ? null : article}
              highlights={opts.withArticle === false ? [] : [h]}
              savingHighlightIds={opts.savingIds ?? new Set()}
              externalError={opts.externalError ?? null}
              onDismissExternalError={onDismissExternalError}
              settings={DEFAULT_READER_SETTINGS}
              focusMode={false}
              jumpTarget={null}
              restoreScrollTop={null}
              onConsumeRestoreScroll={() => {}}
              onClearJump={() => {}}
              onToggleFocus={() => {}}
              onUpdateSettings={() => {}}
              onUpdateArticle={async () => {}}
              onDeleteArticle={async () => {}}
              onCreateHighlight={async () => h}
              onUpdateHighlight={async () => {}}
              onDeleteHighlight={async () => true}
            />
          );
        });
      };

      // 1. Click busy margin card -> shows temporary local "正在保存批注" notice
      renderReader({ savingIds: new Set(["hl-err-prio"]), externalError: null });
      act(() => {
        (container.querySelector(".margin-card") as HTMLElement).click();
      });
      expect(container.textContent).toContain("正在保存批注");

      // 2. External save fails & releases lock -> real DB failure MUST outrank temporary notice!
      renderReader({
        savingIds: new Set(),
        externalError: "保存批注失败：SQLITE_BUSY",
      });
      expect(container.textContent).toContain("保存批注失败：SQLITE_BUSY");
      expect(container.textContent).not.toContain("请稍候完成后再编辑");

      // 3. Dismissing the visible external error invokes onDismissExternalError cleanly
      const dismissBtn = container.querySelector(".reader-shell > div button.icon-btn") as HTMLButtonElement;
      expect(dismissBtn).not.toBeNull();
      act(() => {
        dismissBtn.click();
      });
      expect(onDismissExternalError).toHaveBeenCalledTimes(1);

      // 4. Empty-article ReaderView branch MUST also display externalError visibly
      renderReader({
        withArticle: false,
        savingIds: new Set(),
        externalError: "保存批注失败：空状态可见错误",
      });
      expect(container.textContent).toContain("保存批注失败：空状态可见错误");
    } finally {
      window.requestAnimationFrame = origRaf;
    }
  });

  it("always sends expectedContentRevision matching article.contentRevision when creating a highlight", async () => {
    const article = makeArticle("art-rev", { contentRevision: 4 });
    const createdItem = makeHighlight({
      id: "hl-rev-1",
      articleId: "art-rev",
      quote: "本地优先阅读器",
      startOffset: 5,
      endOffset: 12,
    });
    const onCreateHighlight = vi.fn(async (_input: CreateHighlightInput) => createdItem);

    act(() => {
      root.render(
        <ReaderView
          article={article}
          highlights={[]}
          settings={DEFAULT_READER_SETTINGS}
          focusMode={false}
          jumpTarget={null}
          restoreScrollTop={null}
          onConsumeRestoreScroll={() => {}}
          onClearJump={() => {}}
          onToggleFocus={() => {}}
          onUpdateSettings={() => {}}
          onUpdateArticle={async () => {}}
          onDeleteArticle={async () => {}}
          onCreateHighlight={onCreateHighlight}
          onUpdateHighlight={async () => {}}
          onDeleteHighlight={async () => true}
        />
      );
    });

    const p = container.querySelector('[data-p-idx="0"]')!;
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });

    const amberSwatch = container.querySelector(".selection-popover .swatch-amber") as HTMLButtonElement;
    expect(amberSwatch).not.toBeNull();
    await act(async () => {
      amberSwatch.click();
      await Promise.resolve();
    });

    expect(onCreateHighlight).toHaveBeenCalledTimes(1);
    expect(onCreateHighlight).toHaveBeenCalledWith(
      expect.objectContaining({
        articleId: "art-rev",
        quote: "本地优先阅读器",
        expectedContentRevision: 4,
      })
    );
  });

  it("protects RSS full-text fetch by disabling button when highlights exist and runs cleanly when unlocked", async () => {
    const rssArticle = makeArticle("art-rss-1", {
      sourceType: "rss",
      contentRevision: 2,
      contentMarkdown: "这是 RSS 摘要段落。",
    });
    const hl = makeHighlight({
      id: "hl-lock-1",
      articleId: "art-rss-1",
      quote: "RSS 摘要",
      startOffset: 3,
      endOffset: 9,
    });

    let resolveFetch!: (res: FullTextFetchResult) => void;
    const onFetchFullText = vi.fn(
      (_id: string, _rev: number) =>
        new Promise<FullTextFetchResult>((resolve) => {
          resolveFetch = resolve;
        })
    );

    const renderRss = (art: ArticleDetail, hls: HighlightItem[]) => {
      act(() => {
        root.render(
          <ReaderView
            article={art}
            highlights={hls}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={async () => hl}
            onUpdateHighlight={async () => {}}
            onDeleteHighlight={async () => true}
            onFetchFullText={onFetchFullText}
          />
        );
      });
    };

    // 1. With existing highlight -> button is visible, disabled, and explains anchor-protection lock
    renderRss(rssArticle, [hl]);
    const lockedBtn = Array.from(container.querySelectorAll(".reader-topbar button")).find((b) =>
      b.textContent?.includes("抓取全文")
    ) as HTMLButtonElement;
    expect(lockedBtn).not.toBeUndefined();
    expect(lockedBtn.disabled).toBe(true);
    expect(lockedBtn.title).toContain("已有高亮，已保留原文");
    act(() => {
      lockedBtn.click();
    });
    expect(onFetchFullText).not.toHaveBeenCalled();

    // 2. Without highlights -> enabled, enters loading state on click, prevents duplicate triggers, clears selection on upgrade
    renderRss(rssArticle, []);
    const p = container.querySelector('[data-p-idx="0"]')!;
    selectTextInBlock(p, 0, 5);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });
    expect(container.querySelector(".selection-popover")).not.toBeNull();

    const activeBtn = Array.from(container.querySelectorAll(".reader-topbar button")).find((b) =>
      b.textContent?.includes("抓取全文")
    ) as HTMLButtonElement;
    expect(activeBtn.disabled).toBe(false);

    act(() => {
      activeBtn.click();
    });
    expect(onFetchFullText).toHaveBeenCalledTimes(1);
    expect(onFetchFullText).toHaveBeenCalledWith("art-rss-1", 2);

    const loadingBtn = Array.from(container.querySelectorAll(".reader-topbar button")).find((b) =>
      b.textContent?.includes("抓取中")
    ) as HTMLButtonElement;
    expect(loadingBtn).not.toBeUndefined();
    expect(loadingBtn.disabled).toBe(true);

    const upgradedArticle: ArticleDetail = {
      ...rssArticle,
      contentMarkdown: "这是完整抓取后的全文内容，包含更多章节。",
      contentRevision: 3,
    };
    await act(async () => {
      resolveFetch({
        article: upgradedArticle,
        upgraded: true,
        reason: null,
        mediaQueuedCount: 2,
      });
      await Promise.resolve();
    });
    renderRss(upgradedArticle, []);

    expect(container.querySelector(".selection-popover")).toBeNull();
    expect(container.textContent).toContain("这是完整抓取后的全文内容");
    expect(container.textContent).toContain("已抓取完整正文");
  });

  it("preserves open annotation modal, unsaved draft, and exact highlight UTF-16 offsets when mediaMap updates in place", () => {
    const imgUrl = "https://example.com/diagram.png";
    const articleUncached = makeArticle("art-media", {
      contentRevision: 1,
      contentMarkdown: `前段文本 ![配图](${imgUrl}) 后段核心结论与批注验证。`,
      mediaMap: {},
    });
    const hlAfterImage = makeHighlight({
      id: "hl-after-img",
      articleId: "art-media",
      quote: "后段核心结论",
      note: "已有批注",
      paragraphIndex: 0,
      endParagraphIndex: 0,
      startOffset: 6,
      endOffset: 12,
    });

    const bridgeRef: { current: ReaderBenchmarkBridge | null } = { current: null };
    const origRaf = window.requestAnimationFrame;
    window.requestAnimationFrame = (cb) => {
      cb(performance.now());
      return 1;
    };

    const renderWithArticle = (art: ArticleDetail) => {
      act(() => {
        root.render(
          <ReaderView
            article={art}
            highlights={[hlAfterImage]}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={async () => hlAfterImage}
            onUpdateHighlight={async () => {}}
            onDeleteHighlight={async () => true}
            benchmarkBridgeRef={bridgeRef}
          />
        );
      });
    };

    try {
      // 1. Mount with uncached image placeholder
      renderWithArticle(articleUncached);
      expect(container.querySelector(".kuu-img-placeholder")).not.toBeNull();
      expect(container.querySelector("img.kuu-img")).toBeNull();

      const resolvedBefore = bridgeRef.current!.getResolvedHighlights();
      expect(resolvedBefore).toHaveLength(1);
      const startBefore = resolvedBefore[0].startOffset;
      const endBefore = resolvedBefore[0].endOffset;

      // 2. Open annotation modal and type an unsaved draft
      const card = container.querySelector(".margin-card") as HTMLElement;
      expect(card).not.toBeNull();
      act(() => {
        card.click();
      });

      const textarea = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      expect(textarea).not.toBeNull();
      const nativeSetter = Object.getOwnPropertyDescriptor(
        HTMLTextAreaElement.prototype,
        "value"
      )!.set!;
      act(() => {
        nativeSetter.call(textarea, "图片就绪前正在输入的珍贵草稿");
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });
      expect(textarea.value).toBe("图片就绪前正在输入的珍贵草稿");

      // 3. Media becomes ready in-place (same article.id & contentRevision, updated mediaMap + leadImageHash)
      const articleCached: ArticleDetail = {
        ...articleUncached,
        leadImageHash: "c".repeat(64),
        mediaMap: {
          [imgUrl]: {
            sha256: "c".repeat(64),
            originalUrl: imgUrl,
            mimeType: "image/png",
            width: 900,
            height: 450,
            previewUrl: `kuu-media://localhost/preview/${"c".repeat(64)}`,
            originalLocalUrl: `kuu-media://localhost/original/${"c".repeat(64)}`,
            picgoUrl: null,
          },
        },
      };
      renderWithArticle(articleCached);

      // 4. Placeholder replaced by local kuu-media <img>, modal STILL open with unsaved draft intact, offsets IDENTICAL!
      expect(container.querySelector(".kuu-img-placeholder")).toBeNull();
      expect(container.querySelector("img.kuu-img")).not.toBeNull();

      const textareaAfter = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      expect(textareaAfter).not.toBeNull();
      expect(textareaAfter.value).toBe("图片就绪前正在输入的珍贵草稿");

      const resolvedAfter = bridgeRef.current!.getResolvedHighlights();
      expect(resolvedAfter).toHaveLength(1);
      expect(resolvedAfter[0].startOffset).toBe(startBefore);
      expect(resolvedAfter[0].endOffset).toBe(endBefore);
      expect(resolvedAfter[0].range.toString()).toBe("后段核心结论");
    } finally {
      window.requestAnimationFrame = origRaf;
    }
  });

  it("shows one-click '同步最新正文' recovery button when createHighlight hits a content revision conflict (P1-5)", async () => {
    const article = makeArticle("art-conflict", { contentRevision: 1 });
    const onCreateHighlight = vi.fn(async () => {
      throw new Error("文章正文已更新，请重新划词后创建高亮");
    });
    const onSyncLatestArticle = vi.fn();

    act(() => {
      root.render(
        <ReaderView
          article={article}
          highlights={[]}
          settings={DEFAULT_READER_SETTINGS}
          focusMode={false}
          jumpTarget={null}
          restoreScrollTop={null}
          onConsumeRestoreScroll={() => {}}
          onClearJump={() => {}}
          onToggleFocus={() => {}}
          onUpdateSettings={() => {}}
          onUpdateArticle={async () => {}}
          onDeleteArticle={async () => {}}
          onCreateHighlight={onCreateHighlight}
          onUpdateHighlight={async () => {}}
          onDeleteHighlight={async () => true}
          onSyncLatestArticle={onSyncLatestArticle}
        />
      );
    });

    const p = container.querySelector('[data-p-idx="0"]')!;
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });

    const amberSwatch = container.querySelector(
      ".selection-popover .swatch-amber"
    ) as HTMLButtonElement;
    await act(async () => {
      amberSwatch.click();
      await Promise.resolve();
    });

    expect(container.textContent).toContain("文章正文已更新，请重新划词后创建高亮");
    const syncBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("同步最新正文")
    ) as HTMLButtonElement;
    expect(syncBtn).not.toBeUndefined();

    act(() => {
      syncBtn.click();
    });

    expect(onSyncLatestArticle).toHaveBeenCalledTimes(1);
    expect(container.textContent).not.toContain("文章正文已更新，请重新划词后创建高亮");
  });

  it("opens '原文链接' and in-prose external links via onOpenExternalUrl without navigating while selecting text", async () => {
    const article = makeArticle("art-links", {
      originalUrl: "https://shaonan.blog/posts/demo/",
      contentMarkdown: "正文包含外部参考 [少楠博客](https://shaonan.blog/about/) 链接。",
    });
    const onOpenExternalUrl = vi.fn(async () => {});

    act(() => {
      root.render(
        <ReaderView
          article={article}
          highlights={[]}
          settings={DEFAULT_READER_SETTINGS}
          focusMode={false}
          jumpTarget={null}
          restoreScrollTop={null}
          onConsumeRestoreScroll={() => {}}
          onClearJump={() => {}}
          onToggleFocus={() => {}}
          onUpdateSettings={() => {}}
          onUpdateArticle={async () => {}}
          onDeleteArticle={async () => {}}
          onCreateHighlight={async () => makeHighlight({ articleId: "art-links" })}
          onUpdateHighlight={async () => {}}
          onDeleteHighlight={async () => true}
          onOpenExternalUrl={onOpenExternalUrl}
        />
      );
    });

    // 1. Click header "原文链接"
    const origLink = Array.from(container.querySelectorAll(".article-byline a")).find((a) =>
      a.textContent?.includes("原文链接")
    ) as HTMLAnchorElement;
    expect(origLink).not.toBeUndefined();
    await act(async () => {
      origLink.click();
      await Promise.resolve();
    });
    expect(onOpenExternalUrl).toHaveBeenCalledWith("https://shaonan.blog/posts/demo/");

    // 2. Click external link inside prose body
    const proseLink = container.querySelector(".kuu-prose a[href]") as HTMLAnchorElement;
    expect(proseLink).not.toBeNull();
    await act(async () => {
      proseLink.click();
      await Promise.resolve();
    });
    expect(onOpenExternalUrl).toHaveBeenCalledWith("https://shaonan.blog/about/");
    expect(onOpenExternalUrl).toHaveBeenCalledTimes(2);

    // 3. Non-collapsed text selection on the link must NOT trigger navigation
    selectTextInBlock(proseLink, 0, 2);
    await act(async () => {
      proseLink.click();
      await Promise.resolve();
    });
    expect(onOpenExternalUrl).toHaveBeenCalledTimes(2);
  });

  it("auto-fetches full text once via onFetchFullTextAuto (never manual onFetchFullText) for summary-only rev-1 RSS articles and stays silent on failure", async () => {
    const summaryRss = makeArticle("art-shaonan-1", {
      sourceType: "rss",
      contentRevision: 1,
      originalUrl: "https://shaonan.blog/posts/20260921-gongming/",
      wordCount: 38,
      contentMarkdown: "同是古镇，为何一个让人念念不忘，一个让人索然无味？",
    });
    const onFetchFullTextManual = vi.fn(async (_id: string, _rev: number) => ({
      article: summaryRss,
      upgraded: false,
      reason: null,
      mediaQueuedCount: 0,
    }));
    const onFetchFullTextAuto = vi.fn(async (_id: string, _rev: number) => {
      throw new Error("HTTP 429 Too Many Requests");
    });

    await act(async () => {
      root.render(
        <ReaderView
          article={summaryRss}
          highlights={[]}
          settings={DEFAULT_READER_SETTINGS}
          focusMode={false}
          jumpTarget={null}
          restoreScrollTop={null}
          onConsumeRestoreScroll={() => {}}
          onClearJump={() => {}}
          onToggleFocus={() => {}}
          onUpdateSettings={() => {}}
          onUpdateArticle={async () => {}}
          onDeleteArticle={async () => {}}
          onCreateHighlight={async () => makeHighlight({ articleId: "art-shaonan-1" })}
          onUpdateHighlight={async () => {}}
          onDeleteHighlight={async () => true}
          onFetchFullText={onFetchFullTextManual}
          onFetchFullTextAuto={onFetchFullTextAuto}
        />
      );
      await Promise.resolve();
    });

    // Dedicated auto endpoint invoked once; manual endpoint NOT invoked; failure stays silent
    expect(onFetchFullTextManual).not.toHaveBeenCalled();
    expect(onFetchFullTextAuto).toHaveBeenCalledTimes(1);
    expect(onFetchFullTextAuto).toHaveBeenCalledWith("art-shaonan-1", 1);
    expect(container.textContent).not.toContain("抓取全文失败");
  });

  it("shows deferred full-text ready banner without wiping selection and guards rapid double-click on createHighlight", async () => {
    const article = makeArticle("art-guard", {
      sourceType: "rss",
      contentRevision: 1,
      wordCount: 300,
      contentMarkdown: "第一句包含本地优先阅读器与批注交互验证，用于测试并发双击与延迟切换。",
    });
    const createdItem = makeHighlight({
      id: "hl-once",
      articleId: "art-guard",
      quote: "本地优先阅读器",
      startOffset: 5,
      endOffset: 12,
    });
    let resolveCreate!: (item: HighlightItem) => void;
    const onCreateHighlight = vi.fn(
      () =>
        new Promise<HighlightItem>((resolve) => {
          resolveCreate = resolve;
        })
    );
    const onApplyPendingFullText = vi.fn();

    act(() => {
      root.render(
        <ReaderView
          article={article}
          highlights={[]}
          pendingFullTextReady={true}
          onApplyPendingFullText={onApplyPendingFullText}
          settings={DEFAULT_READER_SETTINGS}
          focusMode={false}
          jumpTarget={null}
          restoreScrollTop={null}
          onConsumeRestoreScroll={() => {}}
          onClearJump={() => {}}
          onToggleFocus={() => {}}
          onUpdateSettings={() => {}}
          onUpdateArticle={async () => {}}
          onDeleteArticle={async () => {}}
          onCreateHighlight={onCreateHighlight}
          onUpdateHighlight={async () => {}}
          onDeleteHighlight={async () => true}
        />
      );
    });

    const p = container.querySelector('[data-p-idx="0"]')!;
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });
    expect(container.textContent).toContain("完整正文已就绪");
    expect(container.querySelector(".selection-popover")).not.toBeNull();

    // Rapid double-click on amber swatch while first createHighlight is in flight -> only 1 call!
    const amberBtn = container.querySelector(".selection-popover .swatch-amber") as HTMLButtonElement;
    act(() => {
      amberBtn.click();
      amberBtn.click();
    });
    expect(onCreateHighlight).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveCreate(createdItem);
      await Promise.resolve();
    });

    const switchBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("切换查看")
    ) as HTMLButtonElement;
    expect(switchBtn).not.toBeUndefined();
    act(() => {
      switchBtn.click();
    });
    expect(onApplyPendingFullText).toHaveBeenCalledTimes(1);
  });

  it("disallows creating duplicate overlapping highlights: single overlap edits existing highlight, multi overlap hides creation controls", async () => {
    const article = makeArticle("art-no-dup");
    const h1 = makeHighlight({
      id: "hl-existing-1",
      articleId: "art-no-dup",
      color: "amber",
      quote: "本地优先阅读器",
      note: "原有思考",
      startOffset: 5,
      endOffset: 12,
    });
    const h2 = makeHighlight({
      id: "hl-existing-2",
      articleId: "art-no-dup",
      color: "sky",
      quote: "包含本地优先阅读器与批注",
      startOffset: 3,
      endOffset: 15,
      createdAt: 2000,
    });
    const onCreateHighlight = vi.fn(async () => h1);
    const onUpdateHighlight = vi.fn(async () => {});

    const renderWith = (hls: HighlightItem[]) => {
      act(() => {
        root.render(
          <ReaderView
            article={article}
            highlights={hls}
            settings={DEFAULT_READER_SETTINGS}
            focusMode={false}
            jumpTarget={null}
            restoreScrollTop={null}
            onConsumeRestoreScroll={() => {}}
            onClearJump={() => {}}
            onToggleFocus={() => {}}
            onUpdateSettings={() => {}}
            onUpdateArticle={async () => {}}
            onDeleteArticle={async () => {}}
            onCreateHighlight={onCreateHighlight}
            onUpdateHighlight={onUpdateHighlight}
            onDeleteHighlight={async () => true}
          />
        );
      });
    };

    renderWith([h1]);
    const p = container.querySelector('[data-p-idx="0"]')!;
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });

    // Single overlap -> clicking sky swatch updates existing highlight instead of creating a duplicate
    const skyBtn = container.querySelector(".selection-popover .swatch-sky") as HTMLButtonElement;
    expect(skyBtn).not.toBeNull();
    expect(skyBtn.title).toContain("切换已有高亮颜色");
    await act(async () => {
      skyBtn.click();
      await Promise.resolve();
    });
    expect(onCreateHighlight).not.toHaveBeenCalled();
    expect(onUpdateHighlight).toHaveBeenCalledWith("hl-existing-1", { color: "sky" });

    // Re-select overlapping single highlight -> clicking "编辑批注" opens existing note modal without creating duplicate
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });
    const editNoteBtn = container.querySelector(
      '.selection-popover button[title="编辑已有批注"]'
    ) as HTMLButtonElement;
    expect(editNoteBtn).not.toBeNull();
    act(() => {
      editNoteBtn.click();
    });
    expect(onCreateHighlight).not.toHaveBeenCalled();
    const textarea = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
    expect(textarea).not.toBeNull();
    expect(textarea.value).toBe("原有思考");

    // An open editor owns the interaction, even if a background mouseup reaches the prose.
    renderWith([h1, h2]);
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });
    expect(container.querySelector(".selection-popover")).toBeNull();
    expect(container.querySelector(".modal-card textarea")).toBe(textarea);
    act(() => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    });

    // Multi legacy overlap -> creation swatches & note button are hidden
    selectTextInBlock(p, 5, 12);
    act(() => {
      p.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
    });
    expect(container.querySelector(".selection-popover .swatch-amber")).toBeNull();
    expect(container.textContent).toContain("2 条重叠");
  });

  it("opens TOC only on explicit click without left-edge hover trap, and closes on outside click, Escape, or heading jump", () => {
    const article: ArticleDetail = {
      ...makeArticle("art-toc"),
      contentMarkdown: "## 第一节\n\n第一段正文内容。\n\n## 第二节\n\n第二段正文内容。",
    };

    act(() => {
      root.render(
        <ReaderView
          article={article}
          highlights={[]}
          settings={DEFAULT_READER_SETTINGS}
          focusMode={false}
          jumpTarget={null}
          restoreScrollTop={null}
          onConsumeRestoreScroll={() => {}}
          onClearJump={() => {}}
          onToggleFocus={() => {}}
          onUpdateSettings={() => {}}
          onUpdateArticle={async () => {}}
          onDeleteArticle={async () => {}}
          onCreateHighlight={async () => makeHighlight({})}
          onUpdateHighlight={async () => {}}
          onDeleteHighlight={async () => true}
        />
      );
    });

    // No invisible left-edge hover trigger zone
    expect(container.querySelector(".toc-trigger-zone")).toBeNull();
    expect(container.querySelector(".toc-drawer")).toBeNull();

    // Opens only when clicking the topbar 大纲 button
    const tocBtn = container.querySelector('button[title="大纲目录"]') as HTMLButtonElement;
    expect(tocBtn).not.toBeNull();
    act(() => {
      tocBtn.click();
    });
    expect(container.querySelector(".toc-drawer")).not.toBeNull();

    // Outside click closes TOC
    const prose = container.querySelector(".kuu-prose") as HTMLElement;
    act(() => {
      prose.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
    });
    expect(container.querySelector(".toc-drawer")).toBeNull();

    // Escape closes TOC
    act(() => {
      tocBtn.click();
    });
    expect(container.querySelector(".toc-drawer")).not.toBeNull();
    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(container.querySelector(".toc-drawer")).toBeNull();

    // Clicking a TOC heading closes TOC
    act(() => {
      tocBtn.click();
    });
    const headingBtn = container.querySelector(".toc-heading-btn") as HTMLButtonElement;
    expect(headingBtn).not.toBeNull();
    act(() => {
      headingBtn.click();
    });
    expect(container.querySelector(".toc-drawer")).toBeNull();
  });
});
