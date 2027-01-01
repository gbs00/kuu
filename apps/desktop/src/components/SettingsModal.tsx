import { ArtifactAction } from "./ArtifactAction";
import { Check, Copy, Eraser, X } from "lucide-react";
import { useState } from "react";
import type { IngestServerStatus } from "@kuu/shared";
import { platform } from "../adapters/platform";

interface SettingsModalProps {
  ingestStatus: IngestServerStatus | null;
  onClose: () => void;
}

export function SettingsModal({
  ingestStatus,
  onClose,
}: SettingsModalProps) {
  const [copiedToken, setCopiedToken] = useState(false);
  const [clipboardCleared, setClipboardCleared] = useState(false);
  const handleCopyToken = async () => {
    await platform.copyIngestToken();
    setClipboardCleared(false);
    setCopiedToken(true);
    window.setTimeout(() => setCopiedToken(false), 3000);
  };

  const handleClearClipboard = async () => {
    await platform.clearClipboard();
    setCopiedToken(false);
    setClipboardCleared(true);
    window.setTimeout(() => setClipboardCleared(false), 2000);
  };

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div className="modal-card" onClick={(e) => e.stopPropagation()}>
        <div className="modal-header">
          <h3 className="modal-title">Kuu 设置</h3>
          <button className="icon-btn" onClick={onClose}>
            <X size={16} />
          </button>
        </div>

        <section style={{ marginBottom: 18, paddingBottom: 14, borderBottom: "1px solid var(--border)" }}>
          <h4 style={{ margin: "0 0 10px", fontSize: 13.5 }}>连接浏览器扩展</h4>
          <div style={{ fontSize: 12.5, color: "var(--ink-secondary)", marginBottom: 8 }}>
            连接地址：<code>{ingestStatus?.bindAddr || "http://127.0.0.1:24781"}</code> ·{" "}
            {ingestStatus?.running ? "运行中" : "未启动"}
          </div>
          <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
            <code
              style={{
                padding: "5px 9px",
                borderRadius: 6,
                background: "var(--bg)",
                border: "1px solid var(--border)",
                fontSize: 12,
              }}
            >
              配对密钥 {ingestStatus?.tokenPreview || "••••••••"}
            </code>
            <button className="btn" onClick={handleCopyToken} disabled={!ingestStatus?.running}>
              {copiedToken ? <Check size={13} /> : <Copy size={13} />}
              <span>{copiedToken ? "已复制" : "复制给扩展"}</span>
            </button>
            <button className="btn" onClick={handleClearClipboard} title="粘贴进扩展后立即清空系统剪贴板">
              <Eraser size={13} />
              <span>{clipboardCleared ? "已清空剪贴板" : "清空剪贴板"}</span>
            </button>
          </div>
          <div style={{ fontSize: 11.5, color: "var(--ink-muted)", marginTop: 6 }}>
            请把密钥粘贴到浏览器扩展的连接设置中，不要分享给他人。
          </div>
        </section>
        <section>
          <h4>迁移数据</h4>
          <p>导出文章、批注、订阅源和珍藏图片，便于换机或存档。</p>
          <ArtifactAction />
        </section>
      </div>
    </div>
  );
}
