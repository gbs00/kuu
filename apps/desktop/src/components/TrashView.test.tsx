// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi, afterEach } from "vitest";
import { TrashView, deletionPrompt } from "./TrashView";
import { platform } from "../adapters/platform";
import type { TrashItem } from "@kuu/shared";

const item: TrashItem = {
  id: "a",
  title: "第一篇",
  site: null,
  highlights: 3,
  notes: 1,
  subscribed: true,
  confirmation: "v1",
  trashedAt: Date.now(),
  trashGeneration: "1",
};
afterEach(() => vi.restoreAllMocks());
it.each([true, false])("uses concise deletion prompts (subscribed=%s)", (subscribed) => {
  const target = { ...item, subscribed };
  const rss = subscribed ? "重新获取 RSS 时可能会再次出现。" : "";
  expect(deletionPrompt([target], "move")).toBe("确定删除这篇文章吗？" + rss);
  expect(deletionPrompt([target], "purge")).toBe("确定彻底删除《第一篇》吗？删除后无法恢复。" + rss);
  const clip = { ...item, id: "b", subscribed: false, notes: 0 };
  expect(deletionPrompt([clip, target], "empty")).toBe(
    "确定清空回收站中的 2 篇文章吗？删除后无法恢复。" + rss
  );
});
it("keeps the confirmed snapshot on cancel, restore conflict, purge and changed empty targets", async () => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  const node = document.createElement("div");
  document.body.append(node);
  const root = createRoot(node);
  vi.spyOn(platform, "listTrash").mockResolvedValue([item]);
  const restore = vi.spyOn(platform, "restoreArticle").mockRejectedValue(Error("RestoreConflict"));
  const purge = vi.spyOn(platform, "purgeTrash").mockResolvedValue(0);
  const click = (text: string) =>
    act(async () => {
      Array.from(node.querySelectorAll("button"))
        .find((b) => b.textContent === text)!
        .click();
    });
  try {
    await act(async () => root.render(<TrashView onChanged={() => {}} />));
    await click("还原");
    expect(restore).toHaveBeenCalledWith("a", "1");
    expect(node.textContent).toContain("两篇文章");
    await click("彻底删除");
    expect(node.querySelector('[role="alertdialog"] p')?.textContent).toBe(
      "确定彻底删除《第一篇》吗？删除后无法恢复。重新获取 RSS 时可能会再次出现。"
    );
    await click("取消");
    expect(purge).not.toHaveBeenCalled();
    await click("清空回收站");
    expect(node.querySelector('[role="alertdialog"] p')?.textContent).toBe(
      "确定清空回收站中的 1 篇文章吗？删除后无法恢复。重新获取 RSS 时可能会再次出现。"
    );
    await click("确认永久删除");
    expect(purge).toHaveBeenCalledWith([item]);
    expect(node.textContent).toContain("状态已变化");
    await click("彻底删除");
    await click("确认永久删除");
    expect(purge).toHaveBeenCalledTimes(2);
  } finally {
    act(() => root.unmount());
    node.remove();
  }
});

it("keeps the second page and scroll position across focus, timer and busy transitions", async () => {
  vi.useFakeTimers();
  const node = document.createElement("div");
  document.body.append(node);
  const root = createRoot(node);
  const page = Array.from({ length: 50 }, (_, i) => ({ ...item, id: String(i), title: "row" + i }));
  vi.spyOn(platform, "listTrash").mockImplementation(async (cursor) =>
    cursor ? [{ ...item, title: "第二页" }] : page
  );
  vi.spyOn(platform, "restoreArticle").mockRejectedValue(Error("RestoreConflict"));
  try {
    await act(async () => root.render(<TrashView onChanged={() => {}} />));
    const section = node.querySelector("section")!;
    await act(async () => node.querySelectorAll("button")[101].click());
    section.scrollTop = 512;
    for (const refresh of [
      () => window.dispatchEvent(new Event("focus")),
      () => vi.advanceTimersByTime(60000),
      () => node.querySelectorAll("button")[1].click(),
    ]) {
      await act(async () => {
        refresh();
      });
      expect(section.textContent).toContain("第二页");
      expect(section.scrollTop).toBe(512);
    }
  } finally {
    act(() => root.unmount());
    node.remove();
    vi.useRealTimers();
  }
});
