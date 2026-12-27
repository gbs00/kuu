import { Check, Copy, Eraser, RefreshCw, X } from "lucide-react";
import { useEffect, useState } from "react";
import type {
  ImageUploadStrategy,
  IngestServerStatus,
  PicGoHealthStatus,
  ReaderSettings,
} from "@kuu/shared";
import { platform } from "../adapters/platform";

interface SettingsModalProps {
  settings: ReaderSettings;
  ingestStatus: IngestServerStatus | null;
  onUpdateSettings: (patch: Partial<ReaderSettings>) => Promise<void>;
  onClose: () => void;
}

export function SettingsModal({
  settings,
  ingestStatus,
  onUpdateSettings,
  onClose,
}: SettingsModalProps) {
  const [vaultPath, setVaultPath] = useState(settings.obsidianVaultPath);
  const [clippingsDir, setClippingsDir] = useState(settings.obsidianClippingsDir);
  const [highlightsDir, setHighlightsDir] = useState(settings.obsidianHighlightsDir);
  const [imageStrategy, setImageStrategy] = useState<ImageUploadStrategy>(settings.imageStrategy);
  const [picgoUrl, setPicgoUrl] = useState(settings.picgoServerUrl);
  const [picgoUploader, setPicgoUploader] = useState(settings.picgoUploader);
  const [picgoConfigName, setPicgoConfigName] = useState(settings.picgoConfigName);
  const [picgoHealth, setPicgoHealth] = useState<PicGoHealthStatus | null>(null);
  const [checkingPicgo, setCheckingPicgo] = useState(false);
  const [copiedToken, setCopiedToken] = useState(false);
  const [clipboardCleared, setClipboardCleared] = useState(false);
  const [savedNotice, setSavedNotice] = useState(false);

  const runPicGoCheck = async (targetUrl?: string) => {
    setCheckingPicgo(true);
    try {
      const res = await platform.checkPicGo(targetUrl ?? picgoUrl);
      setPicgoHealth(res);
    } finally {
      setCheckingPicgo(false);
    }
  };

  useEffect(() => {
    runPicGoCheck(settings.picgoServerUrl);
  }, []);

  // Copies token inside Rust backend directly to pbcopy — plaintext NEVER enters JS/WebView!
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

  const handleSave = async () => {
    const cleanPicgoUrl = picgoUrl.trim() || "http://127.0.0.1:36677/upload";
    await onUpdateSettings({
      obsidianVaultPath: vaultPath.trim(),
      obsidianClippingsDir: clippingsDir.trim() || "00-收集箱Inbox/Clippings",
      obsidianHighlightsDir: highlightsDir.trim() || "10-阅读笔记/Highlights",
      imageStrategy,
      picgoServerUrl: cleanPicgoUrl,
      picgoUploader: picgoUploader.trim(),
      picgoConfigName: picgoConfigName.trim(),
    });
    setSavedNotice(true);
    window.setTimeout(() => setSavedNotice(false), 2000);
    await runPicGoCheck(cleanPicgoUrl);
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
          <h4 style={{ margin: "0 0 10px", fontSize: 13.5 }}>浏览器剪存插件连接（Edge / Chrome MV3）</h4>
          <div style={{ fontSize: 12.5, color: "var(--ink-secondary)", marginBottom: 8 }}>
            监听地址：<code>{ingestStatus?.bindAddr || "http://127.0.0.1:24781"}</code> ·{" "}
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
              X-Kuu-Token: {ingestStatus?.tokenPreview || "••••••••"}
            </code>
            <button className="btn" onClick={handleCopyToken} disabled={!ingestStatus?.running}>
              {copiedToken ? <Check size={13} /> : <Copy size={13} />}
              <span>{copiedToken ? "已由本机安全复制" : "复制给扩展"}</span>
            </button>
            <button className="btn" onClick={handleClearClipboard} title="粘贴进扩展后立即清空系统剪贴板">
              <Eraser size={13} />
              <span>{clipboardCleared ? "已清空剪贴板" : "清空剪贴板"}</span>
            </button>
          </div>
          <div style={{ fontSize: 11.5, color: "var(--ink-muted)", marginTop: 6 }}>
            密钥以 0600 权限保存于本机并仅在 Rust 进程内复制，绝不进入前端状态或明文回显。
          </div>
        </section>

        <section style={{ marginBottom: 14 }}>
          <h4 style={{ margin: "0 0 10px", fontSize: 13.5 }}>
            Obsidian B1 双文件同步 & PicGo 图床（Phase 2 直通配置）
          </h4>

          <div className="field-group">
            <label className="field-label">本地 Obsidian Vault 根目录</label>
            <input
              className="text-input"
              value={vaultPath}
              onChange={(e) => setVaultPath(e.target.value)}
              placeholder="/Users/yourname/Documents/MyVault"
            />
          </div>

          <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 10 }}>
            <div className="field-group">
              <label className="field-label">原文归档目录</label>
              <input
                className="text-input"
                value={clippingsDir}
                onChange={(e) => setClippingsDir(e.target.value)}
              />
            </div>
            <div className="field-group">
              <label className="field-label">独立高亮笔记目录</label>
              <input
                className="text-input"
                value={highlightsDir}
                onChange={(e) => setHighlightsDir(e.target.value)}
              />
            </div>
          </div>

          <div className="field-group">
            <label className="field-label">同步到 Obsidian 时的图片处理策略</label>
            <select
              className="select-input"
              value={imageStrategy}
              onChange={(e) => setImageStrategy(e.target.value as ImageUploadStrategy)}
            >
              <option value="picgo">导入时触发本地 PicGo 上传（推荐，暂存箱阶段不上云）</option>
              <option value="obsidian_local">写入 Obsidian 本地附件目录</option>
              <option value="remote_link">保留原始外链</option>
            </select>
          </div>

          {imageStrategy === "picgo" && (
            <>
              <div className="field-group">
                <label className="field-label">PicGo HTTP Server 地址（仅限本机回环）</label>
                <div style={{ display: "flex", gap: 8 }}>
                  <input
                    className="text-input"
                    value={picgoUrl}
                    onChange={(e) => setPicgoUrl(e.target.value)}
                  />
                  <button
                    className="btn"
                    onClick={() => runPicGoCheck(picgoUrl)}
                    disabled={checkingPicgo}
                  >
                    <RefreshCw size={13} />
                    <span>检测</span>
                  </button>
                </div>
                {picgoHealth && (
                  <div
                    style={{
                      fontSize: 12,
                      marginTop: 4,
                      color: picgoHealth.reachable ? "#3d7d56" : "#b45309",
                    }}
                  >
                    {picgoHealth.detail}
                  </div>
                )}
              </div>

              <div style={{ display: "grid", gridTemplateColumns: "1fr 1fr", gap: 10 }}>
                <div className="field-group">
                  <label className="field-label">指定 Uploader（留空用当前默认，如 tcyun）</label>
                  <input
                    className="text-input"
                    value={picgoUploader}
                    onChange={(e) => setPicgoUploader(e.target.value)}
                    placeholder="默认当前图床"
                  />
                </div>
                <div className="field-group">
                  <label className="field-label">指定 ConfigName（可选）</label>
                  <input
                    className="text-input"
                    value={picgoConfigName}
                    onChange={(e) => setPicgoConfigName(e.target.value)}
                    placeholder="留空走默认配置"
                  />
                </div>
              </div>
            </>
          )}
        </section>

        <div style={{ display: "flex", justifyContent: "flex-end", alignItems: "center", gap: 10 }}>
          {savedNotice && <span className="pass-tag">已保存</span>}
          <button className="btn" onClick={onClose}>
            关闭
          </button>
          <button className="btn primary" onClick={handleSave}>
            保存设置
          </button>
        </div>
      </div>
    </div>
  );
}
