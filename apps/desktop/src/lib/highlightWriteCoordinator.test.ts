// @vitest-environment jsdom
import { expect, it, vi, afterEach } from "vitest";
import { createHighlightWriteCoordinator } from "./highlightWriteCoordinator";
import { platform } from "../adapters/platform";
import type { HighlightItem } from "@kuu/shared";
afterEach(() => vi.restoreAllMocks());
it("allows only the authorized pre-trash write, compares raw text against trimmed storage and releases failed writes", async () => {
  const coordinator = createHighlightWriteCoordinator();
  const unguard = coordinator.guardArticle("a");
  const meta = { articleId: "a", generation: "7", draftRevisionAtSubmit: 2, session: "reader-A" };
  const data = { id: "h", note: "  甲  " };
  const save = vi
    .spyOn(platform, "updateHighlight")
    .mockRejectedValueOnce(Error("conflict"))
    .mockResolvedValue({
      articleId: "a",
      id: "h",
      note: "甲",
      trashGeneration: "7",
    } as HighlightItem);
  const remove = vi.spyOn(platform, "deleteHighlight").mockResolvedValue(true);
  const listen = vi.fn();
  coordinator.subscribe(listen);
  await expect(coordinator.updateHighlight(data, "reader", meta)).rejects.toThrow("处理文章");
  await expect(coordinator.deleteHighlight("h", { ...meta, source: "highlights" })).rejects.toThrow(
    "处理文章"
  );
  const allowed = { ...meta, authorizedSave: true };
  await expect(coordinator.updateHighlight(data, "reader", allowed)).rejects.toThrow("conflict");
  expect(coordinator.isBusy("h")).toBe(false);
  await coordinator.updateHighlight(data, "reader", allowed);
  expect(save).toHaveBeenCalledWith(data, "7");
  expect(listen).toHaveBeenCalledWith(
    expect.objectContaining({
      type: "updated",
      session: "reader-A",
      submittedNote: "  甲  ",
      draftRevisionAtSubmit: 2,
    })
  );
  unguard();
  await coordinator.deleteHighlight("h", { ...meta, source: "reader" });
  expect(remove).toHaveBeenCalledWith("h", "7");
});

it("matches Rust White_Space for NEL and retains BOM as note text", async () => {
  const coordinator = createHighlightWriteCoordinator();
  const meta = { generation: "1", articleId: "a" };
  vi.spyOn(platform, "updateHighlight").mockResolvedValue({
    id: "h",
    articleId: "a",
    trashGeneration: "1",
    note: "\uFEFF正文",
  } as HighlightItem);
  await expect(
    coordinator.updateHighlight({ id: "h", note: "\u0085\uFEFF正文\u0085" }, "reader", meta)
  ).resolves.toMatchObject({ note: "\uFEFF正文" });
  await expect(
    coordinator.updateHighlight({ id: "h", note: "正文" }, "reader", meta)
  ).rejects.toThrow("核对");
});
