import { articleDates, publicSource } from "../lib/articleDisplay";
import { useVirtualizer } from "@tanstack/react-virtual";
import { Highlighter, Search, Star, X } from "lucide-react";
import { useEffect, useRef } from "react";
import type { ArticleSummary } from "@kuu/shared";

interface ArticleListProps {
  items: ArticleSummary[];
  totalCount: number;
  selectedId: string | null;
  search: string;
  loading: boolean;
  hasMore: boolean;
  embedded?: boolean;
  section?: string;
  rssOnly?: boolean;
  onSearchChange: (val: string) => void;
  onSelect: (id: string) => void;
  onLoadMore: () => void;
}

const emptyText: Record<string, string> = {
  inbox: "暂存箱里还没有文章，可以用浏览器扩展或手动剪存。",
  library: "还没有移入文库的文章。",
  archive: "归档的文章会保存在这里。",
  starred: "给文章加星，方便下次找到它。",
  feeds: "这里还没有订阅文章，试试刷新订阅。",
};

export function ArticleList({
  items,
  totalCount,
  selectedId,
  search,
  loading,
  hasMore,
  embedded = false,
  section = "inbox",
  rssOnly = false,
  onSearchChange,
  onSelect,
  onLoadMore,
}: ArticleListProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);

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
            placeholder="搜索标题或正文"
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
        </div>
      </div>

      <div className="list-scroll" ref={scrollRef}>
        {items.length === 0 && !loading ? (
          <div className="empty-state" style={{ padding: 24 }}>
            {search.trim() ? "没有找到匹配的文章，换个关键词试试。" : emptyText[section]}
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
              const dates = articleDates(item);
              const site = publicSource(item.originalUrl) ? item.siteName || new URL(item.originalUrl).hostname : "本地";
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
                    <div className="article-row-title">{item.displayTitle}</div>
                    <div className="article-row-excerpt">{item.displayExcerpt}</div>
                    <div className="article-row-meta">
                      {!rssOnly && (embedded ? item.sourceType !== "rss" : item.sourceType === "rss") && (
                        <span className="source-badge-rss">{embedded ? "剪存" : "RSS"}</span>
                      )}
                      <span className="article-source" title={site}>{site}</span>
                      <span title={item.readingTimeMin + " 分钟"}>{item.readingTimeMin > 999 ? "999+" : item.readingTimeMin} 分钟</span>
                      <span title={dates.title}>{embedded && dates.published || dates.clipped}</span>
                      {item.isStarred && <Star size={11} fill="currentColor" />}
                      {item.highlightCount > 0 && (
                        <span style={{ display: "inline-flex", alignItems: "center", gap: 2 }}>
                          <Highlighter size={11} />
                          {item.highlightCount > 999 ? "999+" : item.highlightCount}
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
