import { useCallback, useEffect, useRef, useState } from "react";
import type { TrashItem } from "@kuu/shared";
import { platform } from "../adapters/platform";

export function deletionPrompt(items: TrashItem[], mode: "move" | "purge" | "empty") {
  const rss = items.some((x) => x.subscribed) ? "重新获取 RSS 时可能会再次出现。" : "";
  if (mode === "move") return "确定删除这篇文章吗？" + rss;
  const question =
    mode === "empty"
      ? `确定清空回收站中的 ${items.length} 篇文章吗？`
      : `确定彻底删除《${items[0].title}》吗？`;
  return question + "删除后无法恢复。" + rss;
}

export function trashError(e: unknown) {
  const msg = String(e);
  if (msg.includes("RestoreConflict"))
    return "这个网址已有一篇正在使用的文章。请先将当前文章移入回收站，再还原旧文。两篇文章的原文和批注都会保留。";
  if (/StaleGeneration|ArticleUnavailable|TrashChanged/.test(msg))
    return "文章状态已变化，请刷新后重新确认。";
  return "未能完成操作，请稍后重试。";
}

export function TrashView({ onChanged }: { onChanged: () => void }) {
  const [prompt, setPrompt] = useState<{ text: string; resolve: (yes: boolean) => void } | null>(
    null
  );
  const [rows, setRows] = useState<TrashItem[]>([]);
  const [notice, setNotice] = useState("");
  const [more, setMore] = useState(false);
  const [busy, setBusy] = useState(false);
  const [now, setNow] = useState(Date.now);
  const seq = useRef(0);
  const depth = useRef(1);
  const load = useCallback(async (last?: TrashItem) => {
    const token = ++seq.current;
    try {
      let cursor: [number, string] | null = last ? [last.trashedAt!, last.id] : null;
      const collected: TrashItem[] = [];
      const pages = last ? 1 : depth.current;
      let more = false;
      for (let i = 0; i < pages; i++) {
        const page = await platform.listTrash(cursor);
        if (token !== seq.current) return;
        collected.push(...page);
        more = page.length === 50;
        if (!more) break;
        const end = page[page.length - 1];
        cursor = [end.trashedAt!, end.id];
      }
      if (last && collected.length) depth.current++;
      // One atomic replacement keeps the scroll container mounted at full depth.
      setRows((prev) => (last ? [...prev, ...collected] : collected));
      setMore(more);
    } catch (e) {
      setNotice(trashError(e));
    }
  }, []);
  useEffect(() => {
    if (!busy) void load();
    const refresh = () => {
      if (!busy) void load();
    };
    window.addEventListener("focus", refresh);
    const timer = setInterval(() => {
      setNow(Date.now());
      refresh();
    }, 60000);
    return () => {
      seq.current++;
      clearInterval(timer);
      window.removeEventListener("focus", refresh);
    };
  }, [load, busy]);
  const act = async (mode: "restore" | "empty" | "purge", item?: TrashItem) => {
    if (busy) return;
    setBusy(true);
    setNotice("");
    let deleted = 0;
    try {
      if (mode === "restore" && item) await platform.restoreArticle(item.id, item.trashGeneration);
      else if (mode !== "restore") {
        const targets = item ? [item] : [...rows];
        if (!item && more) {
          let page: TrashItem[];
          do {
            const last = targets[targets.length - 1];
            page = await platform.listTrash([last.trashedAt!, last.id]);
            targets.push(...page);
          } while (page.length === 50);
        }
        const confirmed = await new Promise<boolean>((resolve) =>
          setPrompt({ text: deletionPrompt(targets, mode), resolve })
        );
        if (!confirmed) return;
        for (let i = 0; i < targets.length; i += 50)
          deleted += await platform.purgeTrash(targets.slice(i, i + 50));
        if (deleted !== targets.length)
          setNotice("已删除 " + deleted + " 篇，其余文章状态已变化，请重新确认。");
      }
      onChanged();
    } catch (e) {
      setNotice((deleted ? "已删除 " + deleted + " 篇。" : "") + trashError(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section className="trash-view">
      <div className="trash-line">
        <h2>回收站</h2>
        <button className="btn" disabled={busy || !rows.length} onClick={() => void act("empty")}>
          清空回收站
        </button>
      </div>
      <p>移入回收站的文章将在 24 小时后自动删除。</p>
      {prompt && (
        <div className="modal-backdrop" role="alertdialog" aria-modal="true">
          <div className="modal-card">
            <p>{prompt.text}</p>
            <button
              className="btn"
              autoFocus
              onClick={() => {
                setPrompt(null);
                prompt.resolve(false);
              }}
            >
              取消
            </button>
            <button
              className="btn"
              onClick={() => {
                setPrompt(null);
                prompt.resolve(true);
              }}
            >
              确认永久删除
            </button>
          </div>
        </div>
      )}
      {notice && <p role="alert">{notice}</p>}
      {!rows.length && !notice && <p>回收站是空的</p>}
      {rows.map((x) => (
        <div className="trash-line" key={x.id}>
          <div>
            <strong>{x.title}</strong>
            <p>
              {x.site && x.site + " · "}
              {x.notes} 条批注 ·{" "}
              {x.trashGeneration === "0"
                ? "等待手动处理"
                : "剩余 " +
                  Math.max(0, Math.ceil((x.trashedAt! + 86400000 - now) / 60000)) +
                  " 分钟"}
            </p>
          </div>
          <button disabled={busy} className="btn" onClick={() => void act("restore", x)}>
            还原
          </button>
          <button disabled={busy} className="btn" onClick={() => void act("purge", x)}>
            彻底删除
          </button>
        </div>
      ))}
      {more && (
        <button className="btn" disabled={busy} onClick={() => void load(rows[rows.length - 1])}>
          加载更多
        </button>
      )}
    </section>
  );
}
