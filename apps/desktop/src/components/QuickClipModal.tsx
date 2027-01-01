import { publicSource } from "../lib/articleDisplay";
import { X } from "lucide-react";
import { useState } from "react";
import type { ArticleDetail } from "@kuu/shared";
import { platform } from "../adapters/platform";

interface QuickClipModalProps {
  onClipped: (article: ArticleDetail) => void;
  onClose: () => void;
}

export function QuickClipModal({ onClipped, onClose }: QuickClipModalProps) {
  const [url, setUrl] = useState("");
  const [title, setTitle] = useState("");
  const [tags, setTags] = useState("");
  const [markdown, setMarkdown] = useState("");
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError("");
    if (!title.trim() || !markdown.trim()) {
      setError("请填写标题和正文 Markdown。");
      return;
    }
    if (url.trim() && (!/^https?:\/\//i.test(url.trim()) || !publicSource(url.trim()))) {
      setError("请填写有效的 HTTP 或 HTTPS 网址，或留空。");
      return;
    }
    setSaving(true);
    try {
      const res = await platform.createClip({
        url: url.trim(),
        title: title.trim(),
        contentMarkdown: markdown,
        tags: tags
          .split(/[,，]/)
          .map((t) => t.trim())
          .filter(Boolean),
        status: "inbox",
        sourceType: "manual",
      });
      if (res.deduplicated) {
        setError("该网址已保存且已保留原文，若需另存可清空来源网址后重新保存。");
        return;
      }
      onClipped(res.article);
      onClose();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="modal-backdrop" onClick={onClose}>
      <div className="modal-card" onClick={(e) => e.stopPropagation()}>
        <div className="modal-header">
          <h3 className="modal-title">手动剪存 / 导入 Markdown</h3>
          <button className="icon-btn" onClick={onClose}>
            <X size={16} />
          </button>
        </div>

        <form onSubmit={handleSubmit}>
          <div className="field-group">
            <label className="field-label">来源网址（选填）</label>
            <input className="text-input" value={url} onChange={(e) => setUrl(e.target.value)} />
          </div>
          <div className="field-group">
            <label className="field-label">标题</label>
            <input
              className="text-input"
              value={title}
              onChange={(e) => setTitle(e.target.value)}
              placeholder="文章标题"
              autoFocus
            />
          </div>
          <div className="field-group">
            <label className="field-label">标签（逗号分隔）</label>
            <input
              className="text-input"
              value={tags}
              onChange={(e) => setTags(e.target.value)}
              placeholder="架构, 随笔"
            />
          </div>
          <div className="field-group">
            <label className="field-label">正文 Markdown</label>
            <textarea
              className="text-area"
              rows={10}
              value={markdown}
              onChange={(e) => setMarkdown(e.target.value)}
              placeholder="粘贴 Markdown 正文..."
            />
          </div>
          {error && <div style={{ color: "#b91c1c", fontSize: 12, marginBottom: 10 }}>{error}</div>}
          <div style={{ display: "flex", justifyContent: "flex-end", gap: 8 }}>
            <button type="button" className="btn" onClick={onClose}>
              取消
            </button>
            <button type="submit" className="btn primary" disabled={saving}>
              {saving ? "保存中..." : "存入暂存箱"}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
