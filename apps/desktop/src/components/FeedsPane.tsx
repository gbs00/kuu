import {
  AlertCircle,
  ChevronDown,
  ChevronUp,
  Download,
  Layers,
  Plus,
  RefreshCw,
  Rss,
  Settings2,
  Trash2,
  Upload,
  X,
} from "lucide-react";
import { useMemo, useRef, useState } from "react";
import type {
  AddFeedInput,
  AddFeedResponse,
  ArticleListQuery,
  FeedItem,
  FeedRefreshResult,
  OpmlImportResult,
  RssStats,
  UpdateFeedPatch,
} from "@kuu/shared";

const MAX_OPML_FILE_BYTES = 2 * 1024 * 1024;

export type FeedScope = "all_subscribed" | "all_rss" | string;

/**
 * Pure query builder mapping a FeedsPane scope to the exact ArticleListQuery filter contract.
 * Concrete feedId intentionally omits sourceType so clipped/manual articles also linked via
 * feed_entries remain visible under that feed.
 */
export function buildFeedArticleListQuery(
  scope: FeedScope
): Pick<ArticleListQuery, "status" | "feedId" | "sourceType" | "onlySubscribedFeeds" | "excludeStress"> {
  if (scope === "all_subscribed") {
    return {
      status: "all",
      onlySubscribedFeeds: true,
      excludeStress: true,
    };
  }
  if (scope === "all_rss") {
    return {
      status: "all",
      sourceType: "rss",
      excludeStress: true,
    };
  }
  return {
    status: "all",
    feedId: scope,
    excludeStress: true,
  };
}

export interface FeedsPaneProps {
  feeds: FeedItem[];
  rssStats?: RssStats | null;
  selectedScope: FeedScope;
  loading?: boolean;
  refreshingAll?: boolean;
  refreshingFeedIds?: ReadonlySet<string>;
  onSelectScope: (scope: FeedScope) => void;
  onAddFeed: (input: AddFeedInput) => Promise<AddFeedResponse>;
  onUpdateFeed: (id: string, patch: UpdateFeedPatch) => Promise<FeedItem>;
  onDeleteFeed: (id: string) => Promise<void>;
  onRefreshFeed: (id: string) => Promise<FeedRefreshResult>;
  onRefreshAllFeeds: () => Promise<FeedRefreshResult[]>;
  onImportOpml: (xmlContent: string) => Promise<OpmlImportResult>;
  onExportOpml: () => Promise<string>;
}

interface FeedFeedback {
  tone: "info" | "error";
  message: string;
  details?: string[];
}

interface EditDraft {
  title: string;
  folder: string;
  fetchIntervalMin: string;
  fetchFullText: boolean;
  enabled: boolean;
}

function getFeedInitial(title: string, url: string): string {
  const cleanedTitle = title.trim().replace(/^[\s"'`“”‘’【】[\]()]+/, "");
  if (cleanedTitle.length > 0) {
    const ch = Array.from(cleanedTitle)[0] || "R";
    return /^[a-z]$/.test(ch) ? ch.toUpperCase() : ch;
  }
  try {
    const host = new URL(url).hostname.replace(/^www\./, "");
    const ch = Array.from(host)[0] || "R";
    return ch.toUpperCase();
  } catch {
    return "R";
  }
}

function getFeedToneIndex(id: string): number {
  let hash = 0;
  for (let i = 0; i < id.length; i++) {
    hash = (hash * 31 + id.charCodeAt(i)) | 0;
  }
  return Math.abs(hash) % 5;
}

function formatRelativeTime(ts: number | null): string {
  if (!ts) return "尚未刷新";
  const diffMs = Math.max(0, Date.now() - ts);
  const diffSec = Math.floor(diffMs / 1000);
  if (diffSec < 60) return "刚刚";
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin} 分钟前`;
  const diffHour = Math.floor(diffMin / 60);
  if (diffHour < 24) return `${diffHour} 小时前`;
  const diffDay = Math.floor(diffHour / 24);
  return `${diffDay} 天前`;
}

function clampInterval(raw: string, fallback: number): number {
  const n = Number(raw);
  if (!Number.isFinite(n)) return Math.max(5, Math.min(1440, fallback));
  return Math.max(5, Math.min(1440, Math.round(n)));
}

export function FeedsPane({
  feeds,
  rssStats = null,
  selectedScope,
  loading = false,
  refreshingAll = false,
  refreshingFeedIds,
  onSelectScope,
  onAddFeed,
  onUpdateFeed,
  onDeleteFeed,
  onRefreshFeed,
  onRefreshAllFeeds,
  onImportOpml,
  onExportOpml,
}: FeedsPaneProps) {
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const [collapsed, setCollapsed] = useState(false);
  const [showAddForm, setShowAddForm] = useState(false);
  const [newUrl, setNewUrl] = useState("");
  const [newFolder, setNewFolder] = useState("");
  const [newFetchFullTextMode, setNewFetchFullTextMode] = useState<"auto" | "on" | "off">("auto");
  const [submittingAdd, setSubmittingAdd] = useState(false);

  const [importingOpml, setImportingOpml] = useState(false);
  const [exportingOpml, setExportingOpml] = useState(false);
  const [feedback, setFeedback] = useState<FeedFeedback | null>(null);

  const [editingFeedId, setEditingFeedId] = useState<string | null>(null);
  const [editDraft, setEditDraft] = useState<EditDraft | null>(null);
  const [savingFeedId, setSavingFeedId] = useState<string | null>(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [deletingFeedId, setDeletingFeedId] = useState<string | null>(null);

  const activeScopeSummary = useMemo(() => {
    if (selectedScope === "all_subscribed") return "全部当前订阅";
    if (selectedScope === "all_rss") return "全部 RSS（含已退订）";
    const found = feeds.find((f) => f.id === selectedScope);
    return found ? found.title || found.url : "订阅源";
  }, [feeds, selectedScope]);

  const groupedFeeds = useMemo(() => {
    const ungrouped: FeedItem[] = [];
    const byFolder = new Map<string, FeedItem[]>();
    for (const feed of feeds) {
      const folder = (feed.folder || "").trim();
      if (!folder) {
        ungrouped.push(feed);
      } else {
        const list = byFolder.get(folder) ?? [];
        list.push(feed);
        byFolder.set(folder, list);
      }
    }
    const groups: Array<{ folder: string; items: FeedItem[] }> = [];
    if (ungrouped.length > 0) {
      groups.push({ folder: "", items: ungrouped });
    }
    const sortedFolders = Array.from(byFolder.keys()).sort((a, b) => a.localeCompare(b));
    for (const folder of sortedFolders) {
      groups.push({ folder, items: byFolder.get(folder)! });
    }
    return groups;
  }, [feeds]);

  const openConfig = (feed: FeedItem) => {
    if (editingFeedId === feed.id) {
      setEditingFeedId(null);
      setEditDraft(null);
      setConfirmDeleteId(null);
      return;
    }
    setEditingFeedId(feed.id);
    setConfirmDeleteId(null);
    setEditDraft({
      title: feed.title,
      folder: feed.folder,
      fetchIntervalMin: String(feed.fetchIntervalMin),
      fetchFullText: feed.fetchFullText,
      enabled: feed.enabled,
    });
  };

  const handleAddSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmedUrl = newUrl.trim();
    if (!trimmedUrl || submittingAdd) return;
    setSubmittingAdd(true);
    setFeedback(null);
    try {
      const res = await onAddFeed({
        url: trimmedUrl,
        folder: newFolder.trim() || undefined,
        fetchFullText:
          newFetchFullTextMode === "auto" ? undefined : newFetchFullTextMode === "on",
      });
      setNewUrl("");
      setNewFolder("");
      setNewFetchFullTextMode("auto");
      setShowAddForm(false);
      onSelectScope(res.feed.id);
      if (res.alreadySubscribed) {
        setFeedback({
          tone: "info",
          message: `「${res.feed.title}」已在订阅列表中`,
        });
      } else if (res.initialRefresh?.error) {
        setFeedback({
          tone: "error",
          message: `已添加「${res.feed.title}」，首次抓取失败：${res.initialRefresh.error}`,
        });
      } else {
        const added = res.initialRefresh?.addedCount ?? 0;
        setFeedback({
          tone: "info",
          message: `已订阅「${res.feed.title}」（新增 ${added} 篇）`,
        });
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setFeedback({
        tone: "error",
        message: `添加订阅失败：${msg}`,
      });
    } finally {
      setSubmittingAdd(false);
    }
  };

  const handleRefreshSingle = async (feed: FeedItem) => {
    if (refreshingAll || refreshingFeedIds?.has(feed.id)) return;
    setFeedback(null);
    try {
      const res = await onRefreshFeed(feed.id);
      if (res.error) {
        setFeedback({
          tone: "error",
          message: `刷新「${res.feedTitle || feed.title}」失败：${res.error}`,
        });
      } else if (res.notModified && res.addedCount === 0 && res.linkedCount === 0) {
        setFeedback({
          tone: "info",
          message: `「${res.feedTitle || feed.title}」已是最新`,
        });
      } else if (res.addedCount === 0 && res.linkedCount > 0) {
        setFeedback({
          tone: "info",
          message: `「${res.feedTitle || feed.title}」刷新完成，关联 ${res.linkedCount} 篇既有文章`,
        });
      } else {
        const linkedSuffix = res.linkedCount > 0 ? `，关联 ${res.linkedCount} 篇` : "";
        setFeedback({
          tone: "info",
          message: `「${res.feedTitle || feed.title}」刷新完成，新增 ${res.addedCount} 篇${linkedSuffix}`,
        });
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setFeedback({
        tone: "error",
        message: `刷新「${feed.title}」失败：${msg}`,
      });
    }
  };

  const handleRefreshAll = async () => {
    if (refreshingAll || feeds.length === 0) return;
    setFeedback(null);
    try {
      const results = await onRefreshAllFeeds();
      const totalAdded = results.reduce((sum, r) => sum + r.addedCount, 0);
      const totalLinked = results.reduce((sum, r) => sum + r.linkedCount, 0);
      const errorResults = results.filter((r) => Boolean(r.error));
      if (errorResults.length > 0) {
        setFeedback({
          tone: "error",
          message: `全部刷新完成：新增 ${totalAdded} 篇，${errorResults.length} 个源失败`,
          details: errorResults.slice(0, 5).map((r) => `${r.feedTitle}: ${r.error}`),
        });
      } else {
        setFeedback({
          tone: "info",
          message:
            totalAdded > 0 || totalLinked > 0
              ? `全部订阅源已刷新，新增 ${totalAdded} 篇${
                  totalLinked > 0 ? `，关联 ${totalLinked} 篇` : ""
                }`
              : "全部订阅源已是最新",
        });
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setFeedback({
        tone: "error",
        message: `刷新全部订阅源失败：${msg}`,
      });
    }
  };

  const handleSaveConfig = async (feed: FeedItem) => {
    if (!editDraft || savingFeedId) return;
    setSavingFeedId(feed.id);
    setFeedback(null);
    try {
      const interval = clampInterval(editDraft.fetchIntervalMin, feed.fetchIntervalMin);
      await onUpdateFeed(feed.id, {
        title: editDraft.title.trim() || feed.title,
        folder: editDraft.folder.trim(),
        fetchIntervalMin: interval,
        fetchFullText: editDraft.fetchFullText,
        enabled: editDraft.enabled,
      });
      setEditingFeedId(null);
      setEditDraft(null);
      setConfirmDeleteId(null);
      setFeedback({
        tone: "info",
        message: `已保存「${editDraft.title.trim() || feed.title}」设置`,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setFeedback({
        tone: "error",
        message: `保存设置失败：${msg}`,
      });
    } finally {
      setSavingFeedId(null);
    }
  };

  const handleConfirmDelete = async (feed: FeedItem) => {
    if (deletingFeedId) return;
    setDeletingFeedId(feed.id);
    setFeedback(null);
    try {
      await onDeleteFeed(feed.id);
      setEditingFeedId(null);
      setEditDraft(null);
      setConfirmDeleteId(null);
      setFeedback({
        tone: "info",
        message: `已退订「${feed.title}」（已存文章与高亮已保留）`,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setFeedback({
        tone: "error",
        message: `退订失败：${msg}`,
      });
    } finally {
      setDeletingFeedId(null);
    }
  };

  const handleOpmlFileChange = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const file = e.target.files?.[0];
    e.target.value = "";
    if (!file || importingOpml) return;
    if (file.size > MAX_OPML_FILE_BYTES) {
      setFeedback({
        tone: "error",
        message: "OPML 导入失败：文件超过 2 MiB 上限，已拒绝读取。",
      });
      return;
    }
    setImportingOpml(true);
    setFeedback(null);
    try {
      const xmlContent =
        typeof file.text === "function"
          ? await file.text()
          : await new Promise<string>((resolve, reject) => {
              const reader = new FileReader();
              reader.onload = () => resolve(String(reader.result ?? ""));
              reader.onerror = () => reject(reader.error ?? new Error("读取文件失败"));
              reader.readAsText(file);
            });
      const res = await onImportOpml(xmlContent);
      const parts = [`新增 ${res.importedCount} 个`];
      if (res.skippedDuplicateCount > 0) {
        parts.push(`跳过重复 ${res.skippedDuplicateCount} 个`);
      }
      if (res.invalidCount > 0) {
        parts.push(`无效 ${res.invalidCount} 个`);
      }
      setFeedback({
        tone: res.errors.length > 0 && res.importedCount === 0 ? "error" : "info",
        message: `OPML 导入完成：${parts.join("，")}`,
        details: res.errors.slice(0, 5),
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setFeedback({
        tone: "error",
        message: `OPML 导入失败：${msg}`,
      });
    } finally {
      setImportingOpml(false);
    }
  };

  const handleExportOpml = async () => {
    if (exportingOpml || feeds.length === 0) return;
    setExportingOpml(true);
    setFeedback(null);
    try {
      const xml = await onExportOpml();
      if (typeof URL.createObjectURL === "function") {
        const blob = new Blob([xml], { type: "text/xml;charset=utf-8" });
        const url = URL.createObjectURL(blob);
        const link = document.createElement("a");
        const dateStr = new Date().toISOString().slice(0, 10);
        link.href = url;
        link.download = `kuu-feeds-${dateStr}.opml`;
        document.body.appendChild(link);
        link.click();
        link.remove();
        URL.revokeObjectURL(url);
      }
      setFeedback({
        tone: "info",
        message: `已导出 ${feeds.length} 个订阅源为 OPML`,
      });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      setFeedback({
        tone: "error",
        message: `OPML 导出失败：${msg}`,
      });
    } finally {
      setExportingOpml(false);
    }
  };

  return (
    <aside className={`feeds-pane ${collapsed ? "collapsed" : ""}`} aria-label="订阅源管理">
      <div className="feeds-header" data-tauri-drag-region>
        <button
          type="button"
          className="feeds-collapse-btn"
          onClick={() => setCollapsed((v) => !v)}
          title={collapsed ? "展开订阅源列表" : "折叠订阅源列表"}
          aria-label={collapsed ? "展开订阅源列表" : "折叠订阅源列表"}
          aria-expanded={!collapsed}
        >
          {collapsed ? <ChevronDown size={13} /> : <ChevronUp size={13} />}
          <span className="feeds-header-title">
            {collapsed ? activeScopeSummary : "订阅源"}
          </span>
        </button>
        <div className="feeds-header-actions">
          <button
            type="button"
            className="icon-btn"
            style={{ width: 26, height: 26, padding: 0 }}
            disabled={refreshingAll || feeds.length === 0}
            onClick={handleRefreshAll}
            title="刷新全部订阅源"
            aria-label="刷新全部订阅源"
          >
            <RefreshCw size={13} className={refreshingAll ? "kuu-spin" : ""} />
          </button>
          <button
            type="button"
            className={`icon-btn ${showAddForm && !collapsed ? "active" : ""}`}
            style={{ width: 26, height: 26, padding: 0 }}
            onClick={() => {
              if (collapsed) {
                setCollapsed(false);
                setShowAddForm(true);
              } else {
                setShowAddForm((v) => !v);
              }
            }}
            title="添加订阅源"
            aria-label="添加订阅源"
          >
            <Plus size={14} />
          </button>
          <button
            type="button"
            className="icon-btn"
            style={{ width: 26, height: 26, padding: 0 }}
            disabled={importingOpml}
            onClick={() => {
              if (collapsed) setCollapsed(false);
              fileInputRef.current?.click();
            }}
            title="导入 OPML"
            aria-label="导入 OPML"
          >
            <Upload size={13} />
          </button>
          <button
            type="button"
            className="icon-btn"
            style={{ width: 26, height: 26, padding: 0 }}
            disabled={exportingOpml || feeds.length === 0}
            onClick={handleExportOpml}
            title="导出 OPML"
            aria-label="导出 OPML"
          >
            <Download size={13} />
          </button>
          <input
            ref={fileInputRef}
            type="file"
            accept=".opml,.xml,text/xml,application/xml"
            style={{ display: "none" }}
            aria-label="选择 OPML 文件"
            onChange={handleOpmlFileChange}
          />
        </div>
      </div>

      {!collapsed && showAddForm && (
        <form className="feed-add-form" onSubmit={handleAddSubmit}>
          <input
            type="text"
            className="text-input"
            value={newUrl}
            onChange={(e) => setNewUrl(e.target.value)}
            placeholder="RSS 链接或博客首页网址..."
            aria-label="订阅源网址"
            disabled={submittingAdd}
            autoFocus
          />
          <input
            type="text"
            className="text-input"
            value={newFolder}
            onChange={(e) => setNewFolder(e.target.value)}
            placeholder="分组（选填，如 技术）"
            aria-label="订阅源分组"
            disabled={submittingAdd}
          />
          <label className="field-group" style={{ marginBottom: 0 }}>
            <span className="field-label">全文抓取策略</span>
            <select
              className="select-input"
              aria-label="全文抓取策略"
              value={newFetchFullTextMode}
              onChange={(e) =>
                setNewFetchFullTextMode(e.target.value as "auto" | "on" | "off")
              }
              disabled={submittingAdd}
            >
              <option value="auto">自动识别（摘要源自动抓全文）</option>
              <option value="on">始终自动抓取全文</option>
              <option value="off">仅保留 RSS 原始内容</option>
            </select>
          </label>
          <div className="feed-form-actions">
            <button
              type="button"
              className="btn"
              style={{ padding: "4px 10px", fontSize: 12 }}
              disabled={submittingAdd}
              onClick={() => setShowAddForm(false)}
            >
              取消
            </button>
            <button
              type="submit"
              className="btn primary"
              style={{ padding: "4px 12px", fontSize: 12 }}
              disabled={submittingAdd || !newUrl.trim()}
            >
              {submittingAdd ? "订阅中..." : "添加订阅"}
            </button>
          </div>
        </form>
      )}

      {feedback && (
        <div
          className={`feed-feedback ${feedback.tone === "error" ? "error" : ""}`}
          role={feedback.tone === "error" ? "alert" : "status"}
        >
          <div className="feed-feedback-head">
            <span>{feedback.message}</span>
            <button
              type="button"
              className="icon-btn"
              style={{ width: 20, height: 20, padding: 0, flexShrink: 0 }}
              onClick={() => setFeedback(null)}
              aria-label="关闭提示"
            >
              <X size={12} />
            </button>
          </div>
          {feedback.details && feedback.details.length > 0 && (
            <ul className="feed-feedback-details">
              {feedback.details.map((line, i) => (
                <li key={i}>{line}</li>
              ))}
            </ul>
          )}
        </div>
      )}

      {!collapsed && (
      <div className="feeds-scroll">
        <div className="feed-scopes">
          <button
            type="button"
            className={`feed-scope-item ${selectedScope === "all_subscribed" ? "active" : ""}`}
            data-scope="all_subscribed"
            onClick={() => onSelectScope("all_subscribed")}
          >
            <span className="feed-scope-label">
              <Layers size={13} />
              <span>全部当前订阅</span>
            </span>
            {rssStats !== null && (
              <span className="feed-count-badge" data-testid="subscribed-dedup-count">
                {rssStats.totalSubscribedArticles}
              </span>
            )}
          </button>
          <button
            type="button"
            className={`feed-scope-item ${selectedScope === "all_rss" ? "active" : ""}`}
            data-scope="all_rss"
            onClick={() => onSelectScope("all_rss")}
          >
            <span className="feed-scope-label">
              <Rss size={13} />
              <span>全部 RSS（含已退订）</span>
            </span>
            {rssStats !== null && (
              <span className="feed-count-badge" data-testid="all-rss-count">
                {rssStats.totalRssArticles}
              </span>
            )}
          </button>
        </div>

        <div className="nav-divider" style={{ margin: "8px 6px" }} />

        {loading && feeds.length === 0 ? (
          <div className="feeds-empty">正在加载订阅源...</div>
        ) : feeds.length === 0 ? (
          <div className="feeds-empty">
            <div>还没有订阅源</div>
            <button
              type="button"
              className="btn"
              style={{ padding: "5px 10px", fontSize: 12 }}
              onClick={() => setShowAddForm(true)}
            >
              <Plus size={12} />
              <span>添加订阅</span>
            </button>
          </div>
        ) : (
          groupedFeeds.map((group) => (
            <div key={group.folder || "__ungrouped__"} className="feed-folder-group">
              {group.folder && <div className="feed-folder-label">{group.folder}</div>}
              {group.items.map((feed) => {
                const isSelected = selectedScope === feed.id;
                const isRefreshing = Boolean(refreshingFeedIds?.has(feed.id));
                const isEditing = editingFeedId === feed.id;
                const tone = getFeedToneIndex(feed.id);
                const initial = getFeedInitial(feed.title, feed.url);

                return (
                  <div key={feed.id} className="feed-item-wrap">
                    <div
                      className={`feed-row ${isSelected ? "selected" : ""} ${
                        !feed.enabled ? "disabled-feed" : ""
                      }`}
                      data-feed-id={feed.id}
                      role="button"
                      tabIndex={0}
                      onClick={() => onSelectScope(feed.id)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter" || e.key === " ") {
                          e.preventDefault();
                          onSelectScope(feed.id);
                        }
                      }}
                    >
                      <span
                        className={`feed-badge feed-badge-tone-${tone}`}
                        aria-hidden="true"
                      >
                        {initial}
                      </span>
                      <div className="feed-row-body">
                        <div className="feed-row-top">
                          <span className="feed-row-title" title={feed.title || feed.url}>
                            {feed.title || feed.url}
                          </span>
                          <span className="feed-count-badge">{feed.articleCount}</span>
                        </div>
                        <div className="feed-row-sub">
                          <span>
                            {formatRelativeTime(feed.lastSuccessAt ?? feed.lastFetchedAt)}
                          </span>
                          {!feed.enabled && <span className="feed-pill-muted">已暂停</span>}
                        </div>
                        {feed.lastError && (
                          <div className="feed-error-line" title={feed.lastError}>
                            <AlertCircle size={11} style={{ flexShrink: 0 }} />
                            <span>{feed.lastError}</span>
                          </div>
                        )}
                      </div>
                      <div
                        className="feed-row-actions"
                        onClick={(e) => e.stopPropagation()}
                      >
                        <button
                          type="button"
                          className="icon-btn"
                          style={{ width: 22, height: 22, padding: 0 }}
                          disabled={isRefreshing || refreshingAll}
                          onClick={() => handleRefreshSingle(feed)}
                          title="刷新此订阅源"
                          aria-label={`刷新 ${feed.title}`}
                        >
                          <RefreshCw size={12} className={isRefreshing ? "kuu-spin" : ""} />
                        </button>
                        <button
                          type="button"
                          className={`icon-btn ${isEditing ? "active" : ""}`}
                          style={{ width: 22, height: 22, padding: 0 }}
                          onClick={() => openConfig(feed)}
                          title="订阅源设置"
                          aria-label={`设置 ${feed.title}`}
                        >
                          <Settings2 size={12} />
                        </button>
                      </div>
                    </div>

                    {isEditing && editDraft && (
                      <div className="feed-config-panel">
                        <label className="field-group" style={{ marginBottom: 8 }}>
                          <span className="field-label">名称</span>
                          <input
                            type="text"
                            className="text-input"
                            value={editDraft.title}
                            onChange={(e) =>
                              setEditDraft({ ...editDraft, title: e.target.value })
                            }
                          />
                        </label>
                        <label className="field-group" style={{ marginBottom: 8 }}>
                          <span className="field-label">分组</span>
                          <input
                            type="text"
                            className="text-input"
                            value={editDraft.folder}
                            placeholder="留空为未分组"
                            onChange={(e) =>
                              setEditDraft({ ...editDraft, folder: e.target.value })
                            }
                          />
                        </label>
                        <label className="field-group" style={{ marginBottom: 8 }}>
                          <span className="field-label">更新频率（5–1440 分钟）</span>
                          <input
                            type="number"
                            className="text-input"
                            min={5}
                            max={1440}
                            value={editDraft.fetchIntervalMin}
                            onChange={(e) =>
                              setEditDraft({
                                ...editDraft,
                                fetchIntervalMin: e.target.value,
                              })
                            }
                          />
                        </label>
                        <label className="feed-checkbox-row">
                          <input
                            type="checkbox"
                            checked={editDraft.enabled}
                            onChange={(e) =>
                              setEditDraft({ ...editDraft, enabled: e.target.checked })
                            }
                          />
                          <span>启用自动抓取</span>
                        </label>
                        <label className="feed-checkbox-row">
                          <input
                            type="checkbox"
                            checked={editDraft.fetchFullText}
                            onChange={(e) =>
                              setEditDraft({
                                ...editDraft,
                                fetchFullText: e.target.checked,
                              })
                            }
                          />
                          <span>自动抓取全文</span>
                        </label>

                        {confirmDeleteId === feed.id ? (
                          <div className="feed-unsubscribe-confirm">
                            <div className="feed-unsubscribe-note">
                              退订「{feed.title}」？退订后将保留已保存的文章、高亮和批注，仅停止后续抓取。
                            </div>
                            <div className="feed-form-actions">
                              <button
                                type="button"
                                className="btn"
                                style={{ padding: "4px 9px", fontSize: 11.5 }}
                                disabled={deletingFeedId === feed.id}
                                onClick={() => setConfirmDeleteId(null)}
                              >
                                取消
                              </button>
                              <button
                                type="button"
                                className="btn danger-solid"
                                style={{ padding: "4px 10px", fontSize: 11.5 }}
                                disabled={deletingFeedId === feed.id}
                                onClick={() => handleConfirmDelete(feed)}
                              >
                                {deletingFeedId === feed.id ? "退订中..." : "确认退订"}
                              </button>
                            </div>
                          </div>
                        ) : (
                          <div className="feed-config-footer">
                            <button
                              type="button"
                              className="icon-btn danger"
                              style={{ padding: "0 6px", height: 26, fontSize: 11.5 }}
                              onClick={() => setConfirmDeleteId(feed.id)}
                            >
                              <Trash2 size={12} />
                              <span>退订</span>
                            </button>
                            <div style={{ display: "flex", gap: 6 }}>
                              <button
                                type="button"
                                className="btn"
                                style={{ padding: "4px 9px", fontSize: 11.5 }}
                                onClick={() => {
                                  setEditingFeedId(null);
                                  setEditDraft(null);
                                }}
                              >
                                取消
                              </button>
                              <button
                                type="button"
                                className="btn primary"
                                style={{ padding: "4px 10px", fontSize: 11.5 }}
                                disabled={savingFeedId === feed.id}
                                onClick={() => handleSaveConfig(feed)}
                              >
                                {savingFeedId === feed.id ? "保存中..." : "保存"}
                              </button>
                            </div>
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          ))
        )}
      </div>
      )}
    </aside>
  );
}
