import { useVirtualizer } from "@tanstack/react-virtual";
import { Highlighter, Search, Star, X } from "lucide-react";
import { useEffect, useRef } from "react";
import type { ArticleSummary } from "@kuu/shared";

interface ArticleListProps {
  items: ArticleSummary[];
  totalCount: number;
  elapsedMs: number;
  selectedId: string | null;
  search: string;
  loading: boolean;
  hasMore: boolean;
  embedded?: boolean;
  onSearchChange: (val: string) => void;
  onSelect: (id: string) => void;
  onLoadMore: () => void;
  scrollContainerRefExternal?: React.RefObject<HTMLDivElement | null>;
}

function formatDateShort(ts: number): string {
  const d = new Date(ts);
  const m = String(d.getMonth() + 1).padStart(2, "0");
  const day = String(d.getDate()).padStart(2, "0");
  return `${m}-${day}`;
}

export function ArticleList({
  items,
  totalCount,
  elapsedMs,
  selectedId,
  search,
  loading,
  hasMore,
  embedded = false,
  onSearchChange,
  onSelect,
  onLoadMore,
  scrollContainerRefExternal,
}: ArticleListProps) {
  const internalRef = useRef<HTMLDivElement | null>(null);
  const scrollRef = scrollContainerRefExternal ?? internalRef;

  const rowVirtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => 116,
    overscan: 8,
  });

  const virtualItems = rowVirtualizer.getVirtualItems();
  const lastIndex = virtualItems[virtualItems.length - 1]?.index ?? -1;

  useEffect(() => {
    if (hasMore && !loading && lastIndex >= items.length - 10 && items.length > 0) {
      onLoadMore();
    }
  }, [hasMore, loading, lastIndex, items.length, onLoadMore]);

  return (
    <section className={`list-pane ${embedded ? "embedded" : ""}`}>
      <div className="list-header" data-tauri-drag-region={embedded ? undefined : true}>
        <div className="search-box">
          <Search size={14} style={{ color: "var(--ink-muted)", flexShrink: 0 }} />
          <input
            value={search}
            onChange={(e) => onSearchChange(e.target.value)}
            placeholder="检索标题、正文（支持中文分词）..."
          />
          {search && (
            <button
              className="icon-btn"
              style={{ height: 20, padding: "0 4px" }}
              onClick={() => onSearchChange("")}
              title="清除搜索"
            >
              <X size={13} />
            </button>
          )}
        </div>
        <div className="search-meta" data-tauri-drag-region>
          <span style={{ pointerEvents: "none" }}>共 {totalCount.toLocaleString()} 篇</span>
          <span style={{ pointerEvents: "none" }}>
            {elapsedMs > 0 ? `${elapsedMs.toFixed(1)} ms` : ""}
          </span>
        </div>
      </div>

      <div className="list-scroll" ref={scrollRef}>
        {items.length === 0 && !loading ? (
          <div className="empty-state" style={{ padding: 24 }}>
            <div style={{ fontSize: 13 }}>当前视图为空</div>
            <div style={{ fontSize: 12 }}>使用 Edge 剪存插件或点击左下角「手动剪存」添加文章</div>
          </div>
        ) : (
          <div
            style={{
              height: `${rowVirtualizer.getTotalSize()}px`,
              width: "100%",
              position: "relative",
            }}
          >
            {virtualItems.map((vRow) => {
              const item = items[vRow.index];
              if (!item) return null;
              return (
                <div
                  key={item.id}
                  data-index={vRow.index}
                  ref={rowVirtualizer.measureElement}
                  style={{
                    position: "absolute",
                    top: 0,
                    left: 0,
                    width: "100%",
                    transform: `translateY(${vRow.start}px)`,
                    paddingBottom: 4,
                  }}
                >
                  <div
                    className={`article-row ${selectedId === item.id ? "selected" : ""}`}
                    onClick={() => onSelect(item.id)}
                  >
                    <div className="article-row-title">{item.title}</div>
                    <div className="article-row-excerpt">{item.excerpt}</div>
                    <div className="article-row-meta">
                      {item.sourceType === "rss" && (
                        <span className="source-badge-rss" title="RSS 订阅文章">
                          RSS
                        </span>
                      )}
                      <span>{item.siteName || "本地"}</span>
                      <span>·</span>
                      <span>{item.readingTimeMin} 分钟</span>
                      <span>·</span>
                      <span>{formatDateShort(item.clippedAt)}</span>
                      {item.isStarred && <Star size={11} fill="currentColor" />}
                      {item.highlightCount > 0 && (
                        <span style={{ display: "inline-flex", alignItems: "center", gap: 2 }}>
                          <Highlighter size={11} />
                          {item.highlightCount}
                        </span>
                      )}
                    </div>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>
    </section>
  );
}
