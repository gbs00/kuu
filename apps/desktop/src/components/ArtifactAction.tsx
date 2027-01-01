import { useRef, useState } from "react";
import { Download } from "lucide-react";
import { createPortal } from "react-dom";
import type { ArticleDetail, Artifact } from "@kuu/shared";
import { platform } from "../adapters/platform";

export function ArtifactAction({ article }: { article?: ArticleDetail }) {
  const running = useRef(false);
  const [busy, setBusy] = useState(false);
  const [output, setOutput] = useState<Artifact | null>(null);
  const [message, setMessage] = useState("");
  const title = article ? "导出 Markdown" : busy ? "正在导出…" : "迁移数据";
  const run = async () => {
    if (running.current) return;
    running.current = true;
    setBusy(true);
    setOutput(null);
    setMessage("");
    try {
      const artifact = article
        ? await platform.exportMarkdown(article)
        : await platform.createBackup();
      setOutput(artifact);
      setMessage(
        article ? "已保存至下载文件夹的 Kuu/Exports 中" : "已保存至下载文件夹的 Kuu/Backups 中"
      );
    } catch (e) {
      const detail = String(e);
      setMessage(
        detail.includes("已有备份")
          ? "已有备份正在进行"
          : detail.includes("预览环境")
            ? "预览环境无法写入文件"
            : detail.includes("InlineReferenceUnverified")
              ? "内嵌图片无法核实，未生成文件。"
              : "文件未能保存，请确认原图、磁盘空间与下载文件夹权限后重试。"
      );
    } finally {
      running.current = false;
      setBusy(false);
    }
  };
  return (
    <>
      <button
        className={article ? "icon-btn" : "btn"}
        title={title}
        aria-label={title}
        disabled={busy}
        onClick={() => void run()}
      >
        <Download size={16} />
        {!article && title}
      </button>
      {(message || busy) &&
        createPortal(
          <aside className="lifecycle-message" role="status">
            {busy ? "正在导出…" : message}
            {output && (
              <button
                className="btn"
                onClick={() =>
                  void platform
                    .revealArtifact(output.artifactId)
                    .catch(() => setMessage("文件已保存，但无法在访达中定位。"))
                }
              >
                在访达中显示
              </button>
            )}
            {!busy && (
              <button className="btn" onClick={() => setMessage("")}>
                关闭
              </button>
            )}
          </aside>,
          document.body
        )}
    </>
  );
}
