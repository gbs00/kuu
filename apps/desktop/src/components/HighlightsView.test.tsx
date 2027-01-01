// @vitest-environment jsdom
import { act, useEffect, useRef, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  DEFAULT_READER_SETTINGS,
  type ArticleDetail,
  type HighlightItem,
  type HighlightListPage,
  type HighlightListQuery,
} from "@kuu/shared";
import { platform } from "../adapters/platform.js";
import {
  createHighlightWriteCoordinator,
  type HighlightWriteCoordinator,
} from "../lib/highlightWriteCoordinator.js";
import { HighlightsView, type HighlightDraftState } from "./HighlightsView.js";
import { ReaderView } from "./ReaderView.js";

class MockResizeObserver {
  observe() {}
  unobserve() {}
  disconnect() {}
}

function makeHighlight(id: string, color: HighlightItem["color"], note = ""): HighlightItem {
  return {
    id,
    articleId: "art-1",
    articleTitle: "测试文章",
    articleDisplayTitle: "测试文章",
    articleUrl: "https://kuu.local/art-1",
    color,
    quote: `引文内容 ${id}`,
    prefix: "",
    suffix: "",
    paragraphIndex: 1,
    endParagraphIndex: 1,
    startOffset: 0,
    endOffset: 10,
    note,
    tags: [],
    createdAt: 1000,
    updatedAt: 1000,
  };
}

describe("HighlightsView async filter-switch & draft invariants", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    (globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT =
      true;
    (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = MockResizeObserver;
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);

    // Give scroll container a deterministic viewport height so tanstack-virtual renders rows in jsdom
    Object.defineProperty(HTMLElement.prototype, "clientHeight", {
      configurable: true,
      value: 600,
    });
    Object.defineProperty(HTMLElement.prototype, "offsetHeight", {
      configurable: true,
      value: 140,
    });
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    vi.restoreAllMocks();
  });

  it("shows total and loaded annotation counts without query timing", async () => {
    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [makeHighlight("hl-1", "amber")],
      totalCount: 1,
      hasMore: false,
      elapsedMs: 12.3,
    });
    act(() => {
      root.render(
        <HighlightsView refreshTick={0} onJumpToArticle={vi.fn()} onHighlightDeleted={vi.fn()} />
      );
    });
    await act(async () => {
      await new Promise((resolve) => window.setTimeout(resolve, 0));
    });
    const header = container.querySelector(".highlights-header")!;
    expect(header.querySelector("h2 + div")?.textContent).toBe("共 1 条高亮");
    expect(header.textContent).not.toMatch(/耗时|ms/i);
  });

  it("resyncs newly selected filter list when an earlier in-flight delete resolves after switching filters (T1->T5)", async () => {
    const hAmber = makeHighlight("hl-amber", "amber", "暖黄批注");
    const hSage = makeHighlight("hl-sage", "sage", "竹绿批注");
    let deletedFromDb = false;

    const listSpy = vi
      .spyOn(platform, "listHighlights")
      .mockImplementation(async (query: HighlightListQuery): Promise<HighlightListPage> => {
        const pool = deletedFromDb ? [hSage] : [hAmber, hSage];
        const filtered =
          query.color && query.color !== "all"
            ? pool.filter((h) => h.color === query.color)
            : pool;
        return {
          items: filtered,
          totalCount: filtered.length,
          hasMore: false,
          elapsedMs: 1.0,
        };
      });

    let resolveDelete!: (deleted: boolean) => void;
    vi.spyOn(platform, "deleteHighlight").mockImplementation(
      () =>
        new Promise<boolean>((resolve) => {
          resolveDelete = resolve;
        })
    );

    const onHighlightDeleted = vi.fn();

    await act(async () => {
      root.render(
        <HighlightsView
          refreshTick={0}
          onJumpToArticle={() => {}}
          onHighlightDeleted={onHighlightDeleted}
        />
      );
      await new Promise((r) => setTimeout(r, 20));
    });

    // Switch to "暖黄" filter first
    const amberBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "暖黄"
    ) as HTMLButtonElement;
    await act(async () => {
      amberBtn.click();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("引文内容 hl-amber");

    // T1: Click Delete on hAmber (delete stays in flight!)
    const deleteBtn = container.querySelector('button[title="删除高亮"]') as HTMLButtonElement;
    expect(deleteBtn).not.toBeNull();
    act(() => {
      deleteBtn.click();
    });

    // T2 & T3: Immediately switch to "全部" BEFORE delete resolves; query returns BOTH items
    const allBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "全部"
    ) as HTMLButtonElement;
    await act(async () => {
      allBtn.click();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("引文内容 hl-amber");
    expect(container.textContent).toContain("引文内容 hl-sage");

    const callsBeforeDeleteDone = listSpy.mock.calls.length;

    // T4 & T5: In-flight delete now commits in DB and resolves true!
    deletedFromDb = true;
    await act(async () => {
      resolveDelete(true);
      await new Promise((r) => setTimeout(r, 20));
    });

    // Must have resynced the active "全部" filter so hl-amber does NOT linger!
    expect(onHighlightDeleted).toHaveBeenCalledWith("hl-amber", "art-1");
    expect(listSpy.mock.calls.length).toBeGreaterThan(callsBeforeDeleteDone);
    expect(container.textContent).not.toContain("引文内容 hl-amber");
    expect(container.textContent).toContain("引文内容 hl-sage");
    expect(container.textContent).toContain("共 1 条高亮");
  });

  it("keeps edited card mounted under active search when user types newer draft while first save is in flight", async () => {
    let storedNote = "包含关键字KEY的旧批注";
    const baseItem = () => makeHighlight("hl-search-1", "amber", storedNote);

    vi.spyOn(platform, "listHighlights").mockImplementation(
      async (query: HighlightListQuery): Promise<HighlightListPage> => {
        const current = baseItem();
        const q = (query.search || "").trim();
        const matches = !q || current.note.includes(q) || current.quote.includes(q);
        return {
          items: matches ? [current] : [],
          totalCount: matches ? 1 : 0,
          hasMore: false,
          elapsedMs: 1.0,
        };
      }
    );

    const saveResolvers: Array<() => void> = [];
    const updateSpy = vi.spyOn(platform, "updateHighlight").mockImplementation(
      (input) =>
        new Promise<HighlightItem>((resolve) => {
          saveResolvers.push(() => {
            storedNote = input.note ?? storedNote;
            resolve(baseItem());
          });
        })
    );

    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
      await new Promise((r) => setTimeout(r, 20));
    });

    // Type search keyword "KEY" matching old note
    const searchInput = container.querySelector(".search-box input") as HTMLInputElement;
    const inputSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      inputSetter.call(searchInput, "KEY");
      searchInput.dispatchEvent(new Event("input", { bubbles: true }));
      await new Promise((r) => setTimeout(r, 180));
    });
    expect(container.textContent).toContain("包含关键字KEY的旧批注");

    // Open editor, remove "KEY" -> "第一版", click Save (in flight)
    const editBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    act(() => {
      editBtn.click();
    });

    const textarea = container.querySelector("textarea") as HTMLTextAreaElement;
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(textarea, "第一版");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const saveBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("保存批注")
    ) as HTMLButtonElement;
    act(() => {
      saveBtn.click();
    });
    expect(updateSpy).toHaveBeenCalledWith({ id: "hl-search-1", note: "第一版" });

    // Continue typing while first save is in flight
    act(() => {
      taSetter.call(textarea, "第一版，补充KEY内容");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // First save resolves (DB now has "第一版", which does NOT match "KEY"!)
    await act(async () => {
      saveResolvers[0]();
      await new Promise((r) => setTimeout(r, 20));
    });

    // Card and editor MUST remain mounted with the newer draft visible and re-saveable!
    const taAfter = container.querySelector("textarea") as HTMLTextAreaElement;
    expect(taAfter).not.toBeNull();
    expect(taAfter.value).toBe("第一版，补充KEY内容");

    // Click Save again -> saves final version cleanly and closes editor
    const saveBtn2 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("保存批注")
    ) as HTMLButtonElement;
    expect(saveBtn2.disabled).toBe(false);
    act(() => {
      saveBtn2.click();
    });
    await act(async () => {
      saveResolvers[1]();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(updateSpy).toHaveBeenLastCalledWith({ id: "hl-search-1", note: "第一版，补充KEY内容" });
    expect(container.querySelector("textarea")).toBeNull();
    expect(container.textContent).toContain("第一版，补充KEY内容");
  });

  it("keeps edited card mounted even when an in-flight search request races with save and retries (T1->T6)", async () => {
    let storedNote = "包含关键字KEY的旧批注";
    const currentItem = () => makeHighlight("hl-race-card", "amber", storedNote);

    const searchResolvers: Array<() => void> = [];
    vi.spyOn(platform, "listHighlights").mockImplementation(
      (query: HighlightListQuery) =>
        new Promise<HighlightListPage>((resolve) => {
          const finish = () => {
            const item = currentItem();
            const q = (query.search || "").trim();
            const matches = !q || item.note.includes(q) || item.quote.includes(q);
            resolve({
              items: matches ? [item] : [],
              totalCount: matches ? 1 : 0,
              hasMore: false,
              elapsedMs: 1.0,
            });
          };
          if ((query.search || "").trim() === "KEY") {
            searchResolvers.push(finish);
          } else {
            finish();
          }
        })
    );

    const saveResolvers: Array<() => void> = [];
    const updateSpy = vi.spyOn(platform, "updateHighlight").mockImplementation(
      (input) =>
        new Promise<HighlightItem>((resolve) => {
          saveResolvers.push(() => {
            storedNote = input.note ?? storedNote;
            resolve(currentItem());
          });
        })
    );

    // Initial load (no search) renders hl-race-card
    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("包含关键字KEY的旧批注");

    // T1: Type search "KEY" — search request stays IN FLIGHT (not resolved yet)
    const searchInput = container.querySelector(".search-box input") as HTMLInputElement;
    const inputSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      inputSetter.call(searchInput, "KEY");
      searchInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 160));
    });
    expect(searchResolvers.length).toBe(1);

    // T2: Edit old card -> remove "KEY" ("第一版") and click Save (save in flight)
    const editBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    act(() => {
      editBtn.click();
    });
    const textarea = container.querySelector("textarea") as HTMLTextAreaElement;
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(textarea, "第一版");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const saveBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("保存批注")
    ) as HTMLButtonElement;
    act(() => {
      saveBtn.click();
    });

    // T3: Continue typing newer draft while save AND search are both in flight
    act(() => {
      taSetter.call(textarea, "第一版，补充KEY内容");
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // T4: Save resolves first -> DB now has "第一版" (does NOT match "KEY"), writeEpoch advances
    await act(async () => {
      saveResolvers[0]();
      await new Promise((r) => setTimeout(r, 20));
    });

    // T5 & T6: Earlier T1 search resolves -> even if any search retry ran, editor MUST remain mounted!
    await act(async () => {
      while (searchResolvers.length > 0) {
        const fn = searchResolvers.shift()!;
        fn();
        await new Promise((r) => setTimeout(r, 10));
      }
    });

    const taAfterRace = container.querySelector("textarea") as HTMLTextAreaElement;
    expect(taAfterRace).not.toBeNull();
    expect(taAfterRace.value).toBe("第一版，补充KEY内容");

    // Final save submits the newer draft cleanly -> split into 3 explicit async phases:
    // Phase A: resolve second save and confirm final search resync request is enqueued
    const saveBtn2 = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("保存批注")
    ) as HTMLButtonElement;
    act(() => {
      saveBtn2.click();
    });
    await act(async () => {
      saveResolvers[1]();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(updateSpy).toHaveBeenLastCalledWith({
      id: "hl-race-card",
      note: "第一版，补充KEY内容",
    });
    expect(container.querySelector("textarea")).toBeNull();
    expect(searchResolvers.length).toBe(1);

    // Phase B: resolve the final search resync request
    await act(async () => {
      searchResolvers.shift()!();
      await new Promise((r) => setTimeout(r, 20));
    });

    // Phase C: verify authoritative search list, count, and zero pending requests
    expect(searchResolvers.length).toBe(0);
    expect(container.textContent).toContain("第一版，补充KEY内容");
    expect(container.textContent).toContain("共 1 条高亮");
  });

  it("keeps active editor mounted and draft intact across 150-row virtual list when filter moves edited row to deep index or removes it (P1-W1)", async () => {
    const dataset: HighlightItem[] = Array.from({ length: 150 }, (_, idx) =>
      makeHighlight(
        `hl-${idx}`,
        idx === 100 ? "amber" : "sage",
        idx === 100 ? "第100条旧批注" : `竹绿批注 ${idx}`
      )
    );

    vi.spyOn(platform, "listHighlights").mockImplementation(
      async (query: HighlightListQuery): Promise<HighlightListPage> => {
        const filtered =
          query.color && query.color !== "all"
            ? dataset.filter((h) => h.color === query.color)
            : dataset;
        const offset = query.offset ?? 0;
        const limit = query.limit ?? 200;
        const page = filtered.slice(offset, offset + limit);
        return {
          items: page,
          totalCount: filtered.length,
          hasMore: offset + page.length < filtered.length,
          elapsedMs: 1.2,
        };
      }
    );

    const updateSpy = vi.spyOn(platform, "updateHighlight").mockImplementation(async (input) => {
      const target = dataset.find((h) => h.id === input.id)!;
      target.note = input.note ?? target.note;
      return { ...target };
    });

    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // T1: Filter "暖黄" -> only hl-100 at index 0
    const amberBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "暖黄"
    ) as HTMLButtonElement;
    await act(async () => {
      amberBtn.click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("引文内容 hl-100");

    // T2: Open editor on hl-100 and type unsaved draft
    const editBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    act(() => {
      editBtn.click();
    });
    const ta1 = container.querySelector("textarea") as HTMLTextAreaElement;
    expect(ta1).not.toBeNull();
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(ta1, "跨150条虚拟列表保护草稿");
      ta1.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // T3-T6 (Direction 1): Switch to "全部" (150 items, hl-100 moves to index 100 far outside overscan=8!)
    const allBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "全部"
    ) as HTMLButtonElement;
    await act(async () => {
      allBtn.click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("共 150 条高亮");
    // hl-100 row itself is virtualized out at index 100, yet the pinned editor MUST stay mounted with intact draft!
    expect(container.textContent).not.toContain("引文内容 hl-99");
    const taAfterAll = container.querySelector("textarea") as HTMLTextAreaElement;
    expect(taAfterAll).not.toBeNull();
    expect(taAfterAll).toBe(ta1);
    expect(taAfterAll.value).toBe("跨150条虚拟列表保护草稿");

    // Direction 2: Switch to "竹绿" (149 items, hl-100 does not match filter at all)
    const sageBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "竹绿"
    ) as HTMLButtonElement;
    await act(async () => {
      sageBtn.click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("共 149 条高亮");
    const taAfterSage = container.querySelector("textarea") as HTMLTextAreaElement;
    expect(taAfterSage).not.toBeNull();
    expect(taAfterSage).toBe(ta1);
    expect(taAfterSage.value).toBe("跨150条虚拟列表保护草稿");

    // Save still succeeds cleanly from pinned editor
    const saveBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("保存批注")
    ) as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(updateSpy).toHaveBeenCalledWith({
      id: "hl-100",
      note: "跨150条虚拟列表保护草稿",
    });
    expect(container.querySelector("textarea")).toBeNull();
  });

  it("protects unsaved draft when clicking edit again on same card or switching to another card (P1-W2)", async () => {
    const h1 = makeHighlight("hl-dup-1", "amber", "第一版");
    const h2 = makeHighlight("hl-dup-2", "sage", "第二条批注");

    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [h1, h2],
      totalCount: 2,
      hasMore: false,
      elapsedMs: 1.0,
    });

    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // Open editor on h1
    const editButtonsInitial = Array.from(container.querySelectorAll("button")).filter(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement[];
    expect(editButtonsInitial.length).toBe(2);
    act(() => {
      editButtonsInitial[0].click();
    });

    const ta = container.querySelector("textarea") as HTMLTextAreaElement;
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(ta, "第一版，补充未保存内容");
      ta.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // Same card's edit button is now disabled ("编辑中") and clicking its note box NEVER wipes draft!
    const editingBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑中"
    ) as HTMLButtonElement;
    expect(editingBtn).not.toBeNull();
    expect(editingBtn.disabled).toBe(true);
    const notePreview = container.querySelector('[title="正在上方编辑该批注"]') as HTMLElement;
    expect(notePreview).not.toBeNull();
    act(() => {
      notePreview.click();
    });
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe(
      "第一版，补充未保存内容"
    );

    // Clicking edit on h2 while h1 is dirty prompts confirmation instead of silently dropping draft
    const h2EditBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    act(() => {
      h2EditBtn.click();
    });
    expect(container.textContent).toContain("当前草稿尚未保存");
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe(
      "第一版，补充未保存内容"
    );

    // Click "继续编辑" -> keeps h1 draft
    const keepBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "继续编辑"
    ) as HTMLButtonElement;
    act(() => {
      keepBtn.click();
    });
    expect(container.textContent).not.toContain("当前草稿尚未保存");
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe(
      "第一版，补充未保存内容"
    );

    // Click h2 edit again -> explicitly confirm "放弃并切换" -> switches to h2 cleanly
    act(() => {
      h2EditBtn.click();
    });
    const discardBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "放弃并切换"
    ) as HTMLButtonElement;
    act(() => {
      discardBtn.click();
    });
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe("第二条批注");
  });

  it("preserves active filter totalCount when deleting a pinned edited highlight from another filter (P2-W1)", async () => {
    const hAmber = makeHighlight("hl-foreign-amber", "amber", "暖黄待删");
    const sages = [
      makeHighlight("hl-sage-1", "sage", "竹绿1"),
      makeHighlight("hl-sage-2", "sage", "竹绿2"),
      makeHighlight("hl-sage-3", "sage", "竹绿3"),
    ];
    let amberDeleted = false;

    const listSpy = vi
      .spyOn(platform, "listHighlights")
      .mockImplementation(async (query: HighlightListQuery): Promise<HighlightListPage> => {
        const pool = amberDeleted ? [...sages] : [hAmber, ...sages];
        const filtered =
          query.color && query.color !== "all"
            ? pool.filter((h) => h.color === query.color)
            : pool;
        return {
          items: filtered,
          totalCount: filtered.length,
          hasMore: false,
          elapsedMs: 1.0,
        };
      });

    vi.spyOn(platform, "deleteHighlight").mockImplementation(async (id: string) => {
      if (id === hAmber.id) {
        amberDeleted = true;
        return true;
      }
      return false;
    });

    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // 1. Filter "暖黄" and open editor on hAmber
    const amberBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "暖黄"
    ) as HTMLButtonElement;
    await act(async () => {
      amberBtn.click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    const editBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    act(() => {
      editBtn.click();
    });

    // 2. Switch to "竹绿" -> shows 3 sage highlights while hAmber editor stays pinned
    const sageBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "竹绿"
    ) as HTMLButtonElement;
    await act(async () => {
      sageBtn.click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("共 3 条高亮");
    expect(container.querySelector('[data-pinned-highlight-editor="hl-foreign-amber"]')).not.toBeNull();

    const callsBeforeDelete = listSpy.mock.calls.length;

    // 3. Delete the foreign pinned hAmber from the pinned editor
    const pinnedDeleteBtn = container.querySelector(
      '[data-pinned-highlight-editor="hl-foreign-amber"] button[title="删除当前高亮"]'
    ) as HTMLButtonElement;
    expect(pinnedDeleteBtn).not.toBeNull();
    await act(async () => {
      pinnedDeleteBtn.click();
      await new Promise((r) => setTimeout(r, 20));
    });

    // 4. Authoritative resync ran and "竹绿" count MUST remain 3 (never decremented to 2)!
    expect(listSpy.mock.calls.length).toBeGreaterThan(callsBeforeDelete);
    expect(container.querySelector('[data-pinned-highlight-editor]')).toBeNull();
    expect(container.textContent).toContain("共 3 条高亮");
    expect(container.textContent).toContain("引文内容 hl-sage-1");
    expect(container.textContent).toContain("引文内容 hl-sage-2");
    expect(container.textContent).toContain("引文内容 hl-sage-3");
  });

  it("preserves unsaved draft across jumping to article (parent unmount & remount) and clears after save (P1-X1)", async () => {
    let storedNote = "原始批注";
    const getItem = () => makeHighlight("hl-nav-1", "amber", storedNote);

    vi.spyOn(platform, "listHighlights").mockImplementation(async () => ({
      items: [getItem()],
      totalCount: 1,
      hasMore: false,
      elapsedMs: 1.0,
    }));
    const updateSpy = vi.spyOn(platform, "updateHighlight").mockImplementation(async (input) => {
      storedNote = input.note ?? storedNote;
      return getItem();
    });

    function ParentHarness() {
      const [view, setView] = useState<"highlights" | "reader">("highlights");
      const [draft, setDraft] = useState<HighlightDraftState | null>(null);
      const coordRef = useRef<HighlightWriteCoordinator | null>(null);
      if (!coordRef.current) coordRef.current = createHighlightWriteCoordinator();
      return view === "highlights" ? (
        <HighlightsView
          refreshTick={0}
          coordinator={coordRef.current}
          initialDraft={draft}
          onDraftChange={setDraft}
          onJumpToArticle={() => setView("reader")}
        />
      ) : (
        <div>
          <span data-testid="reader-placeholder">阅读原文中</span>
          <button onClick={() => setView("highlights")}>返回高亮与批注</button>
        </div>
      );
    }

    await act(async () => {
      root.render(<ParentHarness />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // Open editor and type unsaved draft
    const editBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    act(() => {
      editBtn.click();
    });
    const ta = container.querySelector("textarea") as HTMLTextAreaElement;
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(ta, "核对原文前写的未保存草稿");
      ta.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // Click article title inside pinned editor -> parent unmounts HighlightsView completely!
    const jumpBtn = container.querySelector(
      '[data-pinned-highlight-editor="hl-nav-1"] button[title*="跳转查看原文"]'
    ) as HTMLButtonElement;
    expect(jumpBtn).not.toBeNull();
    act(() => {
      jumpBtn.click();
    });
    expect(container.querySelector('[data-testid="reader-placeholder"]')).not.toBeNull();
    expect(container.querySelector("textarea")).toBeNull();

    // Return to HighlightsView -> fresh instance remounts with exact unsaved draft intact!
    const backBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "返回高亮与批注"
    ) as HTMLButtonElement;
    await act(async () => {
      backBtn.click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    const restoredTa = container.querySelector("textarea") as HTMLTextAreaElement;
    expect(restoredTa).not.toBeNull();
    expect(restoredTa.value).toBe("核对原文前写的未保存草稿");

    // Save submits restored draft and clears persisted draft cleanly
    const saveBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("保存批注")
    ) as HTMLButtonElement;
    await act(async () => {
      saveBtn.click();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(updateSpy).toHaveBeenCalledWith({
      id: "hl-nav-1",
      note: "核对原文前写的未保存草稿",
    });
    expect(container.querySelector("textarea")).toBeNull();
  });

  it("keeps per-ID save lock after closing editor during in-flight save and syncs committed note before search resync finishes (P1-X2)", async () => {
    let storedNote = "旧版KEY";
    const getItem = () => makeHighlight("hl-lock-1", "amber", storedNote);

    const searchResolvers: Array<() => void> = [];
    vi.spyOn(platform, "listHighlights").mockImplementation(
      (query: HighlightListQuery) =>
        new Promise<HighlightListPage>((resolve) => {
          const finish = () => {
            const item = getItem();
            const q = (query.search || "").trim();
            const matches = !q || item.note.includes(q) || item.quote.includes(q);
            resolve({
              items: matches ? [item] : [],
              totalCount: matches ? 1 : 0,
              hasMore: false,
              elapsedMs: 1.0,
            });
          };
          if ((query.search || "").trim() === "KEY") {
            searchResolvers.push(finish);
          } else {
            finish();
          }
        })
    );

    const saveResolvers: Array<() => void> = [];
    vi.spyOn(platform, "updateHighlight").mockImplementation(
      (input) =>
        new Promise<HighlightItem>((resolve) => {
          saveResolvers.push(() => {
            storedNote = input.note ?? storedNote;
            resolve(getItem());
          });
        })
    );
    const deleteSpy = vi.spyOn(platform, "deleteHighlight").mockResolvedValue(true);

    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // Activate search "KEY" and resolve initial search
    const searchInput = container.querySelector(".search-box input") as HTMLInputElement;
    const inputSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      inputSetter.call(searchInput, "KEY");
      searchInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 150));
    });
    expect(searchResolvers.length).toBe(1);
    await act(async () => {
      searchResolvers.shift()!();
      await new Promise((r) => setTimeout(r, 20));
    });

    // Stage 1: Open editor, edit to "第一版KEY", click Save (in flight), then click Cancel/Close!
    const editBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    act(() => {
      editBtn.click();
    });
    const ta = container.querySelector("textarea") as HTMLTextAreaElement;
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(ta, "第一版KEY");
      ta.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const saveBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("保存批注")
    ) as HTMLButtonElement;
    act(() => {
      saveBtn.click();
    });
    const cancelBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "取消"
    ) as HTMLButtonElement;
    act(() => {
      cancelBtn.click();
    });

    // Editor closed, YET per-ID save lock MUST remain active until save resolves!
    expect(container.querySelector("textarea")).toBeNull();
    const rowEditBtnWhileSaving = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "保存中..."
    ) as HTMLButtonElement;
    expect(rowEditBtnWhileSaving).not.toBeNull();
    expect(rowEditBtnWhileSaving.disabled).toBe(true);
    const rowDeleteBtnWhileSaving = container.querySelector(
      'button[title="删除高亮"]'
    ) as HTMLButtonElement;
    expect(rowDeleteBtnWhileSaving.disabled).toBe(true);

    // Clicking the card's note preview while save is in flight MUST NOT reopen stale editor!
    const noteBox = container.querySelector('[title="点击编辑批注"]') as HTMLElement;
    act(() => {
      noteBox.click();
    });
    expect(container.querySelector("textarea")).toBeNull();
    expect(deleteSpy).not.toHaveBeenCalled();

    // Stage 2: Save resolves -> search resync is now enqueued (NOT yet resolved),
    // yet list item MUST already carry "第一版KEY" so reopening initializes fresh text!
    await act(async () => {
      saveResolvers[0]();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(searchResolvers.length).toBe(1);
    expect(container.textContent).toContain("第一版KEY");

    const editBtnAfterSave = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    expect(editBtnAfterSave.disabled).toBe(false);
    act(() => {
      editBtnAfterSave.click();
    });
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe("第一版KEY");

    // Stage 3: Resolve pending search resync -> zero pending requests, editor stays intact
    await act(async () => {
      searchResolvers.shift()!();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(searchResolvers.length).toBe(0);
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe("第一版KEY");
  });

  it("resyncs active search from DB on delete so FTS->LIKE fallback matches appear instead of empty state (P2-X2)", async () => {
    const hFtsMatch = makeHighlight("hl-fts-1", "amber", "包含 Tauri 的批注");
    const hTitleFallback: HighlightItem = {
      ...makeHighlight("hl-like-2", "sage", "普通批注"),
      articleTitle: "Tauri 架构深入指南",
      articleDisplayTitle: "Tauri 架构深入指南",
    };
    let ftsDeleted = false;

    const listSpy = vi
      .spyOn(platform, "listHighlights")
      .mockImplementation(async (query: HighlightListQuery): Promise<HighlightListPage> => {
        const q = (query.search || "").trim();
        if (q === "Tauri") {
          // Mimics Rust db.rs: FTS matches quote/note first; when 0 FTS hits, LIKE falls back to articleTitle!
          const items = ftsDeleted ? [hTitleFallback] : [hFtsMatch];
          return { items, totalCount: items.length, hasMore: false, elapsedMs: 1.0 };
        }
        const pool = ftsDeleted ? [hTitleFallback] : [hFtsMatch, hTitleFallback];
        return { items: pool, totalCount: pool.length, hasMore: false, elapsedMs: 1.0 };
      });

    vi.spyOn(platform, "deleteHighlight").mockImplementation(async (id: string) => {
      if (id === hFtsMatch.id) {
        ftsDeleted = true;
        return true;
      }
      return false;
    });

    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    const searchInput = container.querySelector(".search-box input") as HTMLInputElement;
    const inputSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      inputSetter.call(searchInput, "Tauri");
      searchInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 150));
    });
    expect(container.textContent).toContain("包含 Tauri 的批注");
    expect(container.textContent).not.toContain("Tauri 架构深入指南");

    const callsBeforeDelete = listSpy.mock.calls.length;
    const deleteBtn = container.querySelector('button[title="删除高亮"]') as HTMLButtonElement;
    await act(async () => {
      deleteBtn.click();
      await new Promise((r) => setTimeout(r, 20));
    });

    // Must re-query DB so LIKE fallback hit appears instead of falsely showing 0 results
    expect(listSpy.mock.calls.length).toBeGreaterThan(callsBeforeDelete);
    expect(container.textContent).not.toContain("包含 Tauri 的批注");
    expect(container.textContent).toContain("Tauri 架构深入指南");
    expect(container.textContent).toContain("共 1 条高亮");
  });

  it("never clears Highlight B's persisted draft when an earlier unmounted delete of Highlight A settles late (P1-Y1)", async () => {
    const hA = makeHighlight("hl-del-a", "amber", "批注 A");
    const hB = makeHighlight("hl-keep-b", "sage", "批注 B");
    let aDeleted = false;

    vi.spyOn(platform, "listHighlights").mockImplementation(async () => {
      const items = aDeleted ? [hB] : [hA, hB];
      return { items, totalCount: items.length, hasMore: false, elapsedMs: 1.0 };
    });

    let resolveDeleteA!: (deleted: boolean) => void;
    vi.spyOn(platform, "deleteHighlight").mockImplementation(
      () =>
        new Promise<boolean>((resolve) => {
          resolveDeleteA = (ok) => {
            if (ok) aDeleted = true;
            resolve(ok);
          };
        })
    );

    function AppMirrorHarness() {
      const [view, setView] = useState<"highlights" | "reader">("highlights");
      const [draft, setDraft] = useState<HighlightDraftState | null>(null);
      const coordRef = useRef<HighlightWriteCoordinator | null>(null);
      if (!coordRef.current) coordRef.current = createHighlightWriteCoordinator();
      const coord = coordRef.current;

      useEffect(() => {
        return coord.subscribe((ev) => {
          if (ev.type === "deleted") {
            setDraft((prev) => (prev?.highlight.id === ev.id ? null : prev));
          }
        });
      }, [coord]);

      return view === "highlights" ? (
        <HighlightsView
          refreshTick={0}
          coordinator={coord}
          initialDraft={draft}
          onDraftChange={setDraft}
          onJumpToArticle={() => setView("reader")}
        />
      ) : (
        <div>
          <span data-testid="reader-view">阅读中</span>
          <button onClick={() => setView("highlights")}>返回高亮</button>
        </div>
      );
    }

    await act(async () => {
      root.render(<AppMirrorHarness />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // T1: Open A editor and start deleting A (stays in flight)
    const editButtons1 = Array.from(container.querySelectorAll("button")).filter(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement[];
    act(() => {
      editButtons1[0].click();
    });
    const pinnedDeleteA = container.querySelector(
      '[data-pinned-highlight-editor="hl-del-a"] button[title="删除当前高亮"]'
    ) as HTMLButtonElement;
    act(() => {
      pinnedDeleteA.click();
    });

    // T2: Leave HighlightsView while delete A is in flight (Instance 1 unmounts!)
    const jumpBtn = container.querySelector(
      '[data-pinned-highlight-editor="hl-del-a"] button[title*="跳转查看原文"]'
    ) as HTMLButtonElement;
    act(() => {
      jumpBtn.click();
    });
    expect(container.querySelector('[data-testid="reader-view"]')).not.toBeNull();

    // T3: Return before delete A resolves (Instance 2 mounts; A's buttons MUST still be locked!)
    await act(async () => {
      (Array.from(container.querySelectorAll("button")).find((b) => b.textContent === "返回高亮") as HTMLButtonElement).click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // T4: Open editor on B and type unsaved draft for B
    const bEditBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注" && !(b as HTMLButtonElement).disabled
    ) as HTMLButtonElement;
    expect(bEditBtn).not.toBeUndefined();
    act(() => {
      bEditBtn.click();
    });
    const taB = container.querySelector("textarea") as HTMLTextAreaElement;
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(taB, "B 的重要未保存草稿");
      taB.dispatchEvent(new Event("input", { bubbles: true }));
    });

    // T5: Earlier delete A resolves -> MUST NOT clear B's draft!
    await act(async () => {
      resolveDeleteA(true);
      await new Promise((r) => setTimeout(r, 20));
    });
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe("B 的重要未保存草稿");

    // T6: Navigate to reader and back -> B's draft MUST still survive!
    const jumpBtnB = container.querySelector(
      '[data-pinned-highlight-editor="hl-keep-b"] button[title*="跳转查看原文"]'
    ) as HTMLButtonElement;
    act(() => {
      jumpBtnB.click();
    });
    await act(async () => {
      (Array.from(container.querySelectorAll("button")).find((b) => b.textContent === "返回高亮") as HTMLButtonElement).click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    const taBAfterRoundTrip = container.querySelector("textarea") as HTMLTextAreaElement;
    expect(taBAfterRoundTrip).not.toBeNull();
    expect(taBAfterRoundTrip.value).toBe("B 的重要未保存草稿");
  });

  it("invalidates new instance's stale in-flight list read when cross-remount save commits and honors Rust trim() baseline (P1-Y2 & P2-Y2)", async () => {
    let storedNote = "旧批注";
    const getItem = () => makeHighlight("hl-xmount-1", "amber", storedNote);

    const listResolvers: Array<() => void> = [];
    let holdList = false;
    vi.spyOn(platform, "listHighlights").mockImplementation(
      () =>
        new Promise<HighlightListPage>((resolve) => {
          const snapshotItem = getItem(); // Capture DB state at request start (stale if save commits later!)
          const finish = () =>
            resolve({
              items: [snapshotItem],
              totalCount: 1,
              hasMore: false,
              elapsedMs: 1.0,
            });
          if (holdList) {
            listResolvers.push(finish);
          } else {
            finish();
          }
        })
    );

    let resolveSave!: () => void;
    vi.spyOn(platform, "updateHighlight").mockImplementation(
      (input) =>
        new Promise<HighlightItem>((resolve) => {
          resolveSave = () => {
            // Simulate Rust db.rs .trim() returning trimmed note!
            storedNote = (input.note ?? storedNote).trim();
            resolve(getItem());
          };
        })
    );

    function CrossMountHarness() {
      const [view, setView] = useState<"highlights" | "reader">("highlights");
      const [draft, setDraft] = useState<HighlightDraftState | null>(null);
      const coordRef = useRef<HighlightWriteCoordinator | null>(null);
      if (!coordRef.current) coordRef.current = createHighlightWriteCoordinator();
      const coord = coordRef.current;

      useEffect(() => {
        return coord.subscribe((ev) => {
          if (ev.type === "updated") {
            setDraft((prev) => {
              if (!prev || prev.highlight.id !== ev.id) return prev;
              if (ev.submittedNote !== undefined && prev.draftNote === ev.submittedNote) return null;
              return { ...prev, highlight: ev.item };
            });
          }
        });
      }, [coord]);

      return view === "highlights" ? (
        <HighlightsView
          refreshTick={0}
          coordinator={coord}
          initialDraft={draft}
          onDraftChange={setDraft}
          onJumpToArticle={() => setView("reader")}
        />
      ) : (
        <button onClick={() => setView("highlights")}>返回高亮</button>
      );
    }

    await act(async () => {
      root.render(<CrossMountHarness />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // T1: Instance A submits "第一版 " (trailing space -> Rust trims to "第一版"), save stays in flight
    const editBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === "编辑批注"
    ) as HTMLButtonElement;
    act(() => {
      editBtn.click();
    });
    const ta = container.querySelector("textarea") as HTMLTextAreaElement;
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(ta, "第一版 ");
      ta.dispatchEvent(new Event("input", { bubbles: true }));
    });
    const saveBtn = Array.from(container.querySelectorAll("button")).find((b) =>
      b.textContent?.includes("保存批注")
    ) as HTMLButtonElement;
    act(() => {
      saveBtn.click();
    });

    // T2: Unmount Instance A, hold next list read, remount Instance B
    const jumpBtn = container.querySelector(
      '[data-pinned-highlight-editor="hl-xmount-1"] button[title*="跳转查看原文"]'
    ) as HTMLButtonElement;
    act(() => {
      jumpBtn.click();
    });
    holdList = true;
    await act(async () => {
      (Array.from(container.querySelectorAll("button")).find((b) => b.textContent === "返回高亮") as HTMLButtonElement).click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    // T3: Instance B's stale list read (captured "旧批注") is now in flight
    expect(listResolvers.length).toBe(1);

    // T4: Save resolves (DB now has trimmed "第一版", shared writeEpoch advances!)
    holdList = false;
    await act(async () => {
      resolveSave();
      await new Promise((r) => setTimeout(r, 20));
    });
    // Editor MUST close cleanly even though Rust trimmed trailing whitespace ("第一版 " -> "第一版")!
    expect(container.querySelector("textarea")).toBeNull();

    // T5 & T6: Release Instance B's earlier stale list read ("旧批注") -> MUST be discarded!
    await act(async () => {
      while (listResolvers.length > 0) {
        listResolvers.shift()!();
        await new Promise((r) => setTimeout(r, 20));
      }
    });
    expect(container.textContent).toContain("第一版");
    expect(container.textContent).not.toContain("旧批注");
  });

  it("surfaces cross-mount save failures visibly without swallowing errors (P2-Y1)", async () => {
    const h1 = makeHighlight("hl-err-1", "amber", "原批注");
    vi.spyOn(platform, "listHighlights").mockResolvedValue({
      items: [h1],
      totalCount: 1,
      hasMore: false,
      elapsedMs: 1.0,
    });

    let rejectSave!: (err: Error) => void;
    vi.spyOn(platform, "updateHighlight").mockImplementation(
      () =>
        new Promise<HighlightItem>((_, reject) => {
          rejectSave = reject;
        })
    );

    function ErrorHarness() {
      const [view, setView] = useState<"highlights" | "reader">("highlights");
      const [draft, setDraft] = useState<HighlightDraftState | null>(null);
      const [extError, setExtError] = useState<string | null>(null);
      const coordRef = useRef<HighlightWriteCoordinator | null>(null);
      if (!coordRef.current) coordRef.current = createHighlightWriteCoordinator();
      const coord = coordRef.current;

      useEffect(() => {
        return coord.subscribe((ev) => {
          if (ev.type === "error") {
            setExtError(`保存批注失败：${ev.message}`);
          }
        });
      }, [coord]);

      return view === "highlights" ? (
        <HighlightsView
          refreshTick={0}
          coordinator={coord}
          initialDraft={draft}
          onDraftChange={setDraft}
          externalError={extError}
          onDismissExternalError={() => setExtError(null)}
          onJumpToArticle={() => setView("reader")}
        />
      ) : (
        <div>
          {extError && <div data-testid="reader-error">{extError}</div>}
          <button onClick={() => setView("highlights")}>返回高亮</button>
        </div>
      );
    }

    await act(async () => {
      root.render(<ErrorHarness />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    act(() => {
      (Array.from(container.querySelectorAll("button")).find((b) => b.textContent === "编辑批注") as HTMLButtonElement).click();
    });
    const ta = container.querySelector("textarea") as HTMLTextAreaElement;
    const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
    act(() => {
      taSetter.call(ta, "将要失败的草稿");
      ta.dispatchEvent(new Event("input", { bubbles: true }));
    });
    act(() => {
      (Array.from(container.querySelectorAll("button")).find((b) => b.textContent?.includes("保存批注")) as HTMLButtonElement).click();
    });
    // Navigate away while save is in flight
    act(() => {
      (container.querySelector('[data-pinned-highlight-editor="hl-err-1"] button[title*="跳转查看原文"]') as HTMLButtonElement).click();
    });

    // Save rejects while user is in ReaderView -> error MUST surface visibly!
    await act(async () => {
      rejectSave(new Error("SQLITE_BUSY"));
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.querySelector('[data-testid="reader-error"]')?.textContent).toContain("SQLITE_BUSY");

    // Returning to HighlightsView ALSO preserves the error banner AND the unsaved draft for retry!
    await act(async () => {
      (Array.from(container.querySelectorAll("button")).find((b) => b.textContent === "返回高亮") as HTMLButtonElement).click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("SQLITE_BUSY");
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe("将要失败的草稿");
  });

  it("resyncs active search even when idempotent delete returns false so stale rows cannot linger (P2-Y3)", async () => {
    const hStale = makeHighlight("hl-stale-del", "amber", "包含搜索词KEY");
    let firstLoad = true;
    const listSpy = vi
      .spyOn(platform, "listHighlights")
      .mockImplementation(async (query: HighlightListQuery): Promise<HighlightListPage> => {
        if ((query.search || "").trim() === "KEY") {
          const items = firstLoad ? [hStale] : [];
          firstLoad = false;
          return { items, totalCount: items.length, hasMore: false, elapsedMs: 1.0 };
        }
        return { items: [hStale], totalCount: 1, hasMore: false, elapsedMs: 1.0 };
      });

    // Simulate highlight already deleted elsewhere -> DB returns false!
    vi.spyOn(platform, "deleteHighlight").mockResolvedValue(false);

    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    const searchInput = container.querySelector(".search-box input") as HTMLInputElement;
    const inputSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      inputSetter.call(searchInput, "KEY");
      searchInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 150));
    });
    expect(container.textContent).toContain("包含搜索词KEY");

    const callsBeforeDelete = listSpy.mock.calls.length;
    await act(async () => {
      (container.querySelector('button[title="删除高亮"]') as HTMLButtonElement).click();
      await new Promise((r) => setTimeout(r, 20));
    });

    expect(listSpy.mock.calls.length).toBeGreaterThan(callsBeforeDelete);
    expect(container.textContent).not.toContain("包含搜索词KEY");
    expect(container.textContent).toContain("共 0 条高亮");
  });

  it("locks restored HighlightsView editor read-only during in-flight ReaderView save and never drops newer draft revisions (P1-Z1)", async () => {
    let storedNote = "初始批注";
    const getItem = (): HighlightItem => ({
      ...makeHighlight("hl-dual-1", "amber", storedNote),
      quote: "本地优先阅读器",
      paragraphIndex: 0,
      endParagraphIndex: 0,
      startOffset: 5,
      endOffset: 12,
    });
    const article: ArticleDetail = {
      id: "art-1",
      canonicalUrl: "https://kuu.local/art-1",
      originalUrl: "https://kuu.local/art-1",
      title: "测试文章",
      displayTitle: "测试文章",
      author: "Kuu",
      siteName: "Kuu",
      publishedAt: "2026-12-27",
      clippedAt: 1000,
      updatedAt: 1000,
      status: "inbox",
      sourceType: "manual",
      excerpt: "测试摘要",
      displayExcerpt: "测试摘要",
      wordCount: 30,
      readingTimeMin: 1,
      tags: [],
      leadImageHash: null,
      isStarred: false,
      scrollProgress: 0,
      highlightCount: 1,
      contentMarkdown: "第一句包含本地优先阅读器的核心概念。",
      contentHtml: "",
      contentRevision: 1,
      mediaMap: {},
      obsidianArticlePath: null,
      obsidianNotesPath: null,
      obsidianSyncedAt: null,
    };

    vi.spyOn(platform, "listHighlights").mockImplementation(async () => ({
      items: [getItem()],
      totalCount: 1,
      hasMore: false,
      elapsedMs: 1.0,
    }));

    const saveResolvers: Array<() => void> = [];
    vi.spyOn(platform, "updateHighlight").mockImplementation(
      (input) =>
        new Promise<HighlightItem>((resolve) => {
          saveResolvers.push(() => {
            storedNote = (input.note ?? storedNote).trim();
            resolve(getItem());
          });
        })
    );

    const origRaf = window.requestAnimationFrame;
    const origGetRect = Range.prototype.getBoundingClientRect;
    window.requestAnimationFrame = (cb) => {
      cb(performance.now());
      return 1;
    };
    Range.prototype.getBoundingClientRect = () => new DOMRect(10, 20, 80, 18);

    let exposedCoord!: HighlightWriteCoordinator;

    function RealDualViewHarness() {
      const [view, setView] = useState<"highlights" | "reader">("highlights");
      const [draft, setDraft] = useState<HighlightDraftState | null>(null);
      const draftRef = useRef<HighlightDraftState | null>(null);
      draftRef.current = draft;
      const [readerHighlights, setReaderHighlights] = useState<HighlightItem[]>([getItem()]);
      const [savingIds, setSavingIds] = useState<ReadonlySet<string>>(() => new Set());
      const [deletingIds, setDeletingIds] = useState<ReadonlySet<string>>(() => new Set());
      const coordRef = useRef<HighlightWriteCoordinator | null>(null);
      if (!coordRef.current) coordRef.current = createHighlightWriteCoordinator();
      const coord = coordRef.current;
      exposedCoord = coord;

      useEffect(() => {
        return coord.subscribe((ev) => {
          if (ev.type === "state") {
            setSavingIds(ev.savingIds);
            setDeletingIds(ev.deletingIds);
            return;
          }
          if (ev.type === "updated") {
            setReaderHighlights((prev) => prev.map((h) => (h.id === ev.id ? ev.item : h)));
            setDraft((prev) => {
              if (!prev || prev.highlight.id !== ev.id) return prev;
              if (ev.source === "reader") {
                if (ev.submittedNote === undefined) return { ...prev, highlight: ev.item };
                if (
                  ev.draftRevisionAtSubmit !== undefined &&
                  prev.revision === ev.draftRevisionAtSubmit
                ) {
                  return null;
                }
                return { ...prev, highlight: ev.item };
              }
              return prev.draftNote === ev.submittedNote ? null : { ...prev, highlight: ev.item };
            });
          }
        });
      }, [coord]);

      return view === "highlights" ? (
        <HighlightsView
          refreshTick={0}
          coordinator={coord}
          initialDraft={draft}
          onDraftChange={setDraft}
          onJumpToArticle={() => setView("reader")}
        />
      ) : (
        <div>
          <button data-testid="go-highlights" onClick={() => setView("highlights")}>
            返回高亮页
          </button>
          <ReaderView
            article={article}
            highlights={readerHighlights}
            savingHighlightIds={savingIds}
            deletingHighlightIds={deletingIds}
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
            onCreateHighlight={async () => getItem()}
            onUpdateHighlight={async (id, patch) => {
              const cur = draftRef.current;
              await coord.updateHighlight({ id, ...patch }, "reader", {
                draftRevisionAtSubmit: cur && cur.highlight.id === id ? cur.revision : undefined,
              });
            }}
            onDeleteHighlight={async () => true}
          />
        </div>
      );
    }

    try {
      await act(async () => {
        root.render(<RealDualViewHarness />);
      });
      await act(async () => {
        await new Promise((r) => setTimeout(r, 20));
      });

      // T1: Open H in HighlightsView and type unsaved draft "草稿 A"
      act(() => {
        (Array.from(container.querySelectorAll("button")).find((b) => b.textContent === "编辑批注") as HTMLButtonElement).click();
      });
      const ta1 = container.querySelector("textarea") as HTMLTextAreaElement;
      const taSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
      act(() => {
        taSetter.call(ta1, "草稿 A");
        ta1.dispatchEvent(new Event("input", { bubbles: true }));
      });

      // T2: Jump to real ReaderView
      act(() => {
        (container.querySelector('[data-pinned-highlight-editor="hl-dual-1"] button[title*="跳转查看原文"]') as HTMLButtonElement).click();
      });

      // T3: In real ReaderView, open margin card, edit to "阅读器批注 B", click Save (in flight!)
      const marginCard = container.querySelector(".margin-card") as HTMLElement;
      expect(marginCard).not.toBeNull();
      act(() => {
        marginCard.click();
      });
      const readerTa = container.querySelector(".modal-card textarea") as HTMLTextAreaElement;
      expect(readerTa).not.toBeNull();
      act(() => {
        taSetter.call(readerTa, "阅读器批注 B");
        readerTa.dispatchEvent(new Event("input", { bubbles: true }));
      });
      const readerSaveBtn = Array.from(container.querySelectorAll(".modal-card button")).find((b) =>
        b.textContent?.includes("保存批注")
      ) as HTMLButtonElement;
      act(() => {
        readerSaveBtn.click();
      });

      // T4: Close ReaderView modal ("取消") and return to HighlightsView while reader save is STILL in flight
      const readerCancelBtn = Array.from(container.querySelectorAll(".modal-card button")).find(
        (b) => b.textContent === "取消"
      ) as HTMLButtonElement;
      act(() => {
        readerCancelBtn.click();
      });
      expect(container.querySelector(".modal-card, .margin-card.active")).toBeNull();
      await act(async () => {
        (container.querySelector('[data-testid="go-highlights"]') as HTMLButtonElement).click();
      });
      await act(async () => {
        await new Promise((r) => setTimeout(r, 20));
      });

      // T5: Restored HighlightsView textarea MUST be read-only & reject edits while reader save is in flight!
      const restoredTa = container.querySelector("textarea") as HTMLTextAreaElement;
      expect(restoredTa).not.toBeNull();
      expect(restoredTa.readOnly).toBe(true);
      expect(container.textContent).toContain("阅读器正在保存此高亮的批注");
      act(() => {
        taSetter.call(restoredTa, "草稿 A+");
        restoredTa.dispatchEvent(new Event("input", { bubbles: true }));
      });
      expect(restoredTa.value).toBe("草稿 A");

      // T6: Reader save settles -> clears matched old draft revision cleanly and displays "阅读器批注 B"
      await act(async () => {
        saveResolvers[0]();
        await new Promise((r) => setTimeout(r, 20));
      });
      expect(container.querySelector("textarea")).toBeNull();
      expect(container.textContent).toContain("阅读器批注 B");

      // Additional revision-guard check: an older reader save with stale draftRevisionAtSubmit NEVER wipes a newer draft!
      act(() => {
        (Array.from(container.querySelectorAll("button")).find((b) => b.textContent === "编辑批注") as HTMLButtonElement).click();
      });
      const taNew = container.querySelector("textarea") as HTMLTextAreaElement;
      const staleRev = exposedCoord.nextDraftRevision() - 1;
      act(() => {
        taSetter.call(taNew, "更新后的草稿 A++");
        taNew.dispatchEvent(new Event("input", { bubbles: true }));
      });
      // Fire a reader save carrying an older draftRevisionAtSubmit -> MUST NOT clear "更新后的草稿 A++"
      await act(async () => {
        const staleReaderSave = exposedCoord.updateHighlight(
          { id: "hl-dual-1", note: "迟到的阅读器保存" },
          "reader",
          { draftRevisionAtSubmit: staleRev }
        );
        saveResolvers[1]();
        await staleReaderSave;
        await new Promise((r) => setTimeout(r, 20));
      });
      const taStillThere = container.querySelector("textarea") as HTMLTextAreaElement;
      expect(taStillThere).not.toBeNull();
      expect(taStillThere.value).toBe("更新后的草稿 A++");
    } finally {
      window.requestAnimationFrame = origRaf;
      Range.prototype.getBoundingClientRect = origGetRect;
    }
  });

  it("prunes deleted highlight from search list immediately before async search resync settles (P2-Z2)", async () => {
    const h1 = makeHighlight("hl-prune-1", "amber", "搜索关键词KEY");
    let deletedInDb = false;
    let holdResync = false;
    const resyncResolvers: Array<() => void> = [];

    vi.spyOn(platform, "listHighlights").mockImplementation(
      () =>
        new Promise<HighlightListPage>((resolve) => {
          const finish = () => {
            const items = deletedInDb ? [] : [h1];
            resolve({ items, totalCount: items.length, hasMore: false, elapsedMs: 1.0 });
          };
          if (holdResync) {
            resyncResolvers.push(finish);
          } else {
            finish();
          }
        })
    );
    vi.spyOn(platform, "deleteHighlight").mockImplementation(async () => {
      deletedInDb = true;
      return true;
    });

    await act(async () => {
      root.render(<HighlightsView refreshTick={0} onJumpToArticle={() => {}} />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    const searchInput = container.querySelector(".search-box input") as HTMLInputElement;
    const inputSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => {
      inputSetter.call(searchInput, "KEY");
      searchInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 150));
    });
    expect(container.textContent).toContain("搜索关键词KEY");

    // Hold the post-delete search resync in flight
    holdResync = true;
    await act(async () => {
      (container.querySelector('button[title="删除高亮"]') as HTMLButtonElement).click();
      await new Promise((r) => setTimeout(r, 20));
    });

    // Even BEFORE the async search resync finishes, deleted card is ALREADY removed and cannot be reopened!
    expect(resyncResolvers.length).toBe(1);
    expect(container.textContent).not.toContain("搜索关键词KEY");
    expect(container.querySelector('button[title="删除高亮"]')).toBeNull();

    // Resolve authoritative search resync -> count updates to 0 cleanly
    await act(async () => {
      resyncResolvers.shift()!();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(container.textContent).toContain("共 0 条高亮");
  });

  it("immediately closes restored editor and prunes highlights when parent article is deleted via coordinator (P2-Z3)", async () => {
    const hArt1 = makeHighlight("hl-art1-1", "amber", "文章1的批注");
    let articleDeleted = false;
    const coord = createHighlightWriteCoordinator();

    vi.spyOn(platform, "listHighlights").mockImplementation(async () => ({
      items: articleDeleted ? [] : [hArt1],
      totalCount: articleDeleted ? 0 : 1,
      hasMore: false,
      elapsedMs: 1.0,
    }));

    const draftUpdates: Array<HighlightDraftState | null> = [];
    await act(async () => {
      root.render(
        <HighlightsView
          refreshTick={0}
          coordinator={coord}
          initialDraft={{ highlight: hArt1, draftNote: "正在写的草稿", revision: 1 }}
          onDraftChange={(updater) => {
            const next =
              typeof updater === "function"
                ? updater({ highlight: hArt1, draftNote: "正在写的草稿", revision: 1 })
                : updater;
            draftUpdates.push(next);
          }}
          onJumpToArticle={() => {}}
        />
      );
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect((container.querySelector("textarea") as HTMLTextAreaElement).value).toBe("正在写的草稿");

    // Parent deletes article "art-1" and broadcasts via coordinator
    articleDeleted = true;
    await act(async () => {
      coord.notifyArticleDeleted("art-1");
      await new Promise((r) => setTimeout(r, 20));
    });

    expect(container.querySelector("textarea")).toBeNull();
    expect(container.textContent).not.toContain("文章1的批注");
    expect(container.textContent).toContain("共 0 条高亮");
    expect(draftUpdates[draftUpdates.length - 1]).toBeNull();
  });
});
