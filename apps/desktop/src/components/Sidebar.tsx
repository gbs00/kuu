import {
  Archive,
  BookOpen,
  Highlighter,
  Inbox,
  Plus,
  Rss,
  Settings,
  Star,
  Trash2,
} from "lucide-react";
import type { IngestServerStatus } from "@kuu/shared";

export type NavSection =
  | "inbox"
  | "library"
  | "starred"
  | "archive"
  | "feeds"
  | "highlights"
  | "trash";

interface SidebarProps {
  active: NavSection;
  onSelect: (section: NavSection) => void;
  ingestStatus: IngestServerStatus | null;
  onOpenQuickClip: () => void;
  onOpenSettings: () => void;
}

export function Sidebar({
  active,
  onSelect,
  ingestStatus,
  onOpenQuickClip,
  onOpenSettings,
}: SidebarProps) {
  return (
    <aside className="sidebar">
      <div className="sidebar-drag" data-tauri-drag-region />

      <div className="brand-mark" data-tauri-drag-region>
        <div className="brand-identity" style={{ pointerEvents: "none" }}>
          <img src="/kuu-icon.png" alt="Kuu" className="brand-icon" draggable={false} />
          <span className="brand-word">Kuu</span>
        </div>
        <span
          className={`status-dot ${ingestStatus?.running ? "online" : ""}`}
          title={
            ingestStatus?.running
              ? `本地剪存服务运行中`
              : "剪存服务未运行"
          }
        />
      </div>

      <nav className="nav-group">
        <button
          className={`nav-item ${active === "inbox" ? "active" : ""}`}
          onClick={() => onSelect("inbox")}
        >
          <Inbox size={15} />
          <span>暂存箱</span>
        </button>
        <button
          className={`nav-item ${active === "library" ? "active" : ""}`}
          onClick={() => onSelect("library")}
        >
          <BookOpen size={15} />
          <span>文库</span>
        </button>
        <button
          className={`nav-item ${active === "starred" ? "active" : ""}`}
          onClick={() => onSelect("starred")}
        >
          <Star size={15} />
          <span>星标</span>
        </button>
        <button
          className={`nav-item ${active === "archive" ? "active" : ""}`}
          onClick={() => onSelect("archive")}
        >
          <Archive size={15} />
          <span>归档</span>
        </button>
        <button
          className={`nav-item ${active === "feeds" ? "active" : ""}`}
          onClick={() => onSelect("feeds")}
        >
          <Rss size={15} />
          <span>订阅</span>
        </button>

        <div className="nav-divider" />

        <button
          className={`nav-item ${active === "highlights" ? "active" : ""}`}
          onClick={() => onSelect("highlights")}
        >
          <Highlighter size={15} />
          <span>高亮与批注</span>
        </button>
      </nav>

      <div className="nav-spacer" />

      <div className="nav-group">
        <button className="nav-item" onClick={onOpenQuickClip}>
          <Plus size={15} />
          <span>手动剪存</span>
        </button>
        <button
          className={active === "trash" ? "nav-item active" : "nav-item"}
          onClick={() => onSelect("trash")}
        >
          <Trash2 size={15} />
          <span>回收站</span>
        </button>
        <button className="nav-item" onClick={onOpenSettings}>
          <Settings size={15} />
          <span>设置</span>
        </button>
      </div>
    </aside>
  );
}
