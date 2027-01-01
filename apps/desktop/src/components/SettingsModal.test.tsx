// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi, afterEach } from "vitest";
import { SettingsModal } from "./SettingsModal";
import { ArtifactAction } from "./ArtifactAction";
import { platform } from "../adapters/platform";
import type { ArticleDetail } from "@kuu/shared";
afterEach(() => vi.restoreAllMocks());
it.each(["backup", "markdown"])(
  "prevents concurrent %s requests, retries failed exports and reveals only an opaque ID",
  async (mode) => {
    Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
    const node = document.createElement("div");
    document.body.append(node);
    const root = createRoot(node);
    const action =
      mode === "backup" ? vi.spyOn(platform, "createBackup") : vi.spyOn(platform, "exportMarkdown");
    let fail!: () => void;
    action
      .mockImplementationOnce(
        () =>
          new Promise((_, reject) => {
            fail = () => reject(Error("disk"));
          })
      )
      .mockResolvedValue({ name: "out", artifactId: "opaque" });
    const reveal = vi.spyOn(platform, "revealArtifact").mockRejectedValue(Error("moved"));
    try {
      await act(async () =>
        root.render(
          mode === "backup" ? (
            <SettingsModal ingestStatus={null} onClose={() => {}} />
          ) : (
            <ArtifactAction
              article={{ id: "a", trashGeneration: "3", contentRevision: 4 } as ArticleDetail}
            />
          )
        )
      );
      if (mode === "backup") {
        const section = node.querySelector("section:last-of-type")!;
        expect(section.querySelector("h4")?.textContent).toBe("迁移数据");
        expect(section.querySelector("p")?.textContent).toBe(
          "导出文章、批注、订阅源和珍藏图片，便于换机或存档。"
        );
        expect(node.textContent).not.toMatch(/备份未经加密|回收站内容不包含|本地备份|创建备份/);
        expect(node.querySelector("input[type=checkbox]")).toBeNull();
      }
      const button = node.querySelector<HTMLButtonElement>(
        mode === "backup" ? '[title="迁移数据"]' : '[title="导出 Markdown"]'
      )!;
      if (mode === "backup") expect(button.textContent).toBe("迁移数据");
      act(() => {
        button.click();
        button.click();
      });
      expect(action).toHaveBeenCalledOnce();
      expect(button.disabled).toBe(true);
      expect(document.body.querySelector(".lifecycle-message")?.textContent).toBe("正在导出…");
      if (mode === "backup") expect(button.textContent).toBe("正在导出…");
      await act(async () => fail());
      expect(button.disabled).toBe(false);
      if (mode === "backup") expect(button.textContent).toBe("迁移数据");
      expect(document.body.textContent).toContain("重试");
      await act(async () => button.click());
      expect(action).toHaveBeenCalledTimes(2);
      await act(async () =>
        document.body.querySelector<HTMLButtonElement>(".lifecycle-message button")!.click()
      );
      expect(reveal).toHaveBeenCalledWith("opaque");
      expect(document.body.textContent).toContain("文件已保存");
    } finally {
      act(() => root.unmount());
      node.remove();
    }
  }
);
