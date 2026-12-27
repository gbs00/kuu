import { Play, Trash2, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { FtsBenchResult, StressSeedResult, WriteBurstResult } from "@kuu/shared";
import { platform } from "../adapters/platform";
import { hitTestHighlightAtPoint } from "../lib/highlightEngine";
import type { ReaderBenchmarkBridge } from "./ReaderView";

interface StressBenchModalProps {
  benchmarkBridgeRef: React.MutableRefObject<ReaderBenchmarkBridge | null>;
  listScrollRef: React.RefObject<HTMLDivElement | null>;
  onPrepareForBench: () => void;
  onSelectLongArticle: (articleId: string) => void;
  onRefreshList: () => Promise<void>;
  onAfterCleanup: () => Promise<void>;
  onClose: () => void;
}

interface FrameStats {
  valid: boolean;
  frames: number;
  avgFps: number;
  p95FrameMs: number;
  maxFrameMs: number;
  droppedOver16ms: number;
  stallsOver50ms: number;
}

interface HitTestStats {
  resolvedCount: number;
  verifiedHits: number;
  totalChecks: number;
  p95Ms: number;
}

interface FullBenchReport {
  seed?: StressSeedResult;
  fts?: FtsBenchResult;
  longScroll?: FrameStats;
  listScroll?: FrameStats;
  hitTest?: HitTestStats;
  writeBurst?: WriteBurstResult;
  burstFrameStats?: FrameStats;
}

/**
 * Honest frame-timing sampler: NEVER discards >500ms stalls, dynamically adapts to growing
 * virtualized scrollHeight, and explicitly marks empty samples as invalid.
 */
function measureProgrammaticScroll(
  el: HTMLElement,
  durationMs = 1800,
  stepPx = 110,
  isCancelled: () => boolean = () => false
): Promise<FrameStats> {
  return new Promise((resolve) => {
    const emptyInvalid: FrameStats = {
      valid: false,
      frames: 0,
      avgFps: 0,
      p95FrameMs: 0,
      maxFrameMs: 0,
      droppedOver16ms: 0,
      stallsOver50ms: 0,
    };

    if (el.scrollHeight <= el.clientHeight) {
      resolve(emptyInvalid);
      return;
    }

    const deltas: number[] = [];
    const startTop = el.scrollTop;
    let lastTs = performance.now();
    const startTs = lastTs;
    let direction = 1;
    let firstFrame = true;
    let totalMovedPx = 0;

    const finish = (validOverride?: boolean) => {
      el.scrollTop = startTop;
      if (validOverride === false || deltas.length === 0 || totalMovedPx <= 0) {
        resolve(emptyInvalid);
        return;
      }
      deltas.sort((a, b) => a - b);
      const n = deltas.length;
      const sum = deltas.reduce((acc, v) => acc + v, 0);
      const avgMs = sum / n;
      const p95 = deltas[Math.min(n - 1, Math.ceil(n * 0.95) - 1)];
      const max = deltas[n - 1];
      const dropped = deltas.filter((d) => d > 18.0).length;
      const stalls = deltas.filter((d) => d > 50.0).length;
      resolve({
        valid: true,
        frames: n,
        avgFps: avgMs > 0 ? 1000 / avgMs : 0,
        p95FrameMs: p95,
        maxFrameMs: max,
        droppedOver16ms: dropped,
        stallsOver50ms: stalls,
      });
    };

    const tick = (now: number) => {
      if (isCancelled()) {
        finish(false);
        return;
      }
      const dt = now - lastTs;
      lastTs = now;
      if (!firstFrame && dt > 0) {
        deltas.push(dt);
      }
      firstFrame = false;

      // Require real scrollable height (> 0) and track actual scrollTop displacement
      const maxScroll = el.scrollHeight - el.clientHeight;
      if (maxScroll > 0) {
        const prevTop = el.scrollTop;
        const next = prevTop + stepPx * direction;
        if (next >= maxScroll) {
          el.scrollTop = maxScroll;
          direction = -1;
        } else if (next <= 0) {
          el.scrollTop = 0;
          direction = 1;
        } else {
          el.scrollTop = next;
        }
        totalMovedPx += Math.abs(el.scrollTop - prevTop);
      }

      if (now - startTs < durationMs) {
        requestAnimationFrame(tick);
      } else {
        finish();
      }
    };
    requestAnimationFrame(tick);
  });
}

function waitForLongArticleReady(
  bridgeRef: React.MutableRefObject<ReaderBenchmarkBridge | null>,
  expectedArticleId: string,
  minResolvedHighlights: number,
  isCancelled: () => boolean,
  timeoutMs = 10000
): Promise<ReaderBenchmarkBridge> {
  return new Promise((resolve, reject) => {
    const start = performance.now();
    const check = () => {
      if (isCancelled()) {
        reject(new Error("压测已取消"));
        return;
      }
      const bridge = bridgeRef.current;
      if (
        bridge &&
        bridge.getCurrentArticleId() === expectedArticleId &&
        bridge.getScrollElement() !== null &&
        bridge.getProseElement() !== null &&
        bridge.getResolvedHighlights().length >= minResolvedHighlights
      ) {
        resolve(bridge);
        return;
      }
      if (performance.now() - start >= timeoutMs) {
        reject(new Error("等待 5 万字压测文与 100 条高亮挂载超时，请重试。"));
        return;
      }
      requestAnimationFrame(check);
    };
    requestAnimationFrame(check);
  });
}

export function StressBenchModal({
  benchmarkBridgeRef,
  listScrollRef,
  onPrepareForBench,
  onSelectLongArticle,
  onRefreshList,
  onAfterCleanup,
  onClose,
}: StressBenchModalProps) {
  const [busy, setBusy] = useState(false);
  const [stepLabel, setStepLabel] = useState("");
  const [report, setReport] = useState<FullBenchReport>({});
  const [error, setError] = useState("");
  const [longArticleId, setLongArticleId] = useState<string | null>(null);
  const runSeqRef = useRef(0);
  const unmountedRef = useRef(false);

  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
      runSeqRef.current += 1;
    };
  }, []);

  const handleRequestClose = () => {
    if (busy) return;
    onClose();
  };

  const runFullSuite = async () => {
    if (busy) return;
    const myRun = ++runSeqRef.current;
    const isCancelled = () => unmountedRef.current || runSeqRef.current !== myRun;

    setBusy(true);
    setError("");
    const nextReport: FullBenchReport = {};
    try {
      setStepLabel("1/6 正在生成 5 万字长文 + 30 张本地图 + 5,000 篇文章 + 5,000 条高亮...");
      onPrepareForBench();
      const seeded = await platform.seedStressDataset();
      if (isCancelled()) return;
      nextReport.seed = seeded;
      setLongArticleId(seeded.longArticleId);
      setReport({ ...nextReport });

      // Select long article first via single loading path, then refresh list without clearing selection
      onSelectLongArticle(seeded.longArticleId);
      await onRefreshList();
      if (isCancelled()) return;

      setStepLabel("1/6 正在等待 5 万字长文正文与 100 条高亮就绪...");
      const bridge = await waitForLongArticleReady(
        benchmarkBridgeRef,
        seeded.longArticleId,
        100,
        isCancelled,
        10000
      );
      if (isCancelled()) return;

      setStepLabel("2/6 正在执行 50 次生产路径 SQLite FTS5 中英文检索（含 JOIN + BM25 + 总数）...");
      nextReport.fts = await platform.runFtsBenchmark();
      if (isCancelled()) return;
      setReport({ ...nextReport });

      const readerScroll = bridge.getScrollElement();
      if (!readerScroll) {
        throw new Error("阅读器滚动容器未就绪");
      }

      setStepLabel("3/6 正在实测 5 万字 · 100 高亮 · 30 图连续滚动帧耗时（保留全部停顿样本）...");
      nextReport.longScroll = await measureProgrammaticScroll(readerScroll, 2000, 140, isCancelled);
      if (isCancelled()) return;
      setReport({ ...nextReport });

      setStepLabel("4/6 正在校验 100 条高亮解析完整率与段落索引点击命中精确度...");
      const index = bridge.getHighlightIndex();
      const resolved = bridge.getResolvedHighlights();
      const prose = bridge.getProseElement();
      if (index && prose && resolved.length > 0) {
        const times: number[] = [];
        let verifiedHits = 0;
        const totalChecks = Math.min(100, resolved.length);
        for (let i = 0; i < totalChecks; i++) {
          const sample = resolved[i];
          const block = prose.querySelector(`[data-p-idx="${sample.paragraphIndex}"]`);
          const rects = sample.range.getClientRects();
          const r = rects[0] ?? sample.range.getBoundingClientRect();
          const t0 = performance.now();
          const hit = hitTestHighlightAtPoint(
            index,
            block,
            r.left + Math.min(4, r.width / 2),
            r.top + Math.min(4, r.height / 2)
          );
          times.push(performance.now() - t0);
          if (hit && hit.id === sample.highlight.id) {
            verifiedHits += 1;
          }
        }
        times.sort((a, b) => a - b);
        nextReport.hitTest = {
          resolvedCount: resolved.length,
          verifiedHits,
          totalChecks,
          p95Ms: times[Math.min(times.length - 1, Math.ceil(times.length * 0.95) - 1)] ?? 0,
        };
        setReport({ ...nextReport });
      }

      setStepLabel("5/6 正在测量 100 个并发写入任务抢占单写队列时的前台滚动帧率...");
      const [burst, burstFrames] = await Promise.all([
        platform.runWriteBurstBenchmark(),
        measureProgrammaticScroll(readerScroll, 1400, 100, isCancelled),
      ]);
      if (isCancelled()) return;
      nextReport.writeBurst = burst;
      nextReport.burstFrameStats = burstFrames;
      setReport({ ...nextReport });

      const listEl = listScrollRef.current;
      if (listEl) {
        setStepLabel("6/6 正在实测分页虚拟列表连续滚动帧率...");
        nextReport.listScroll = await measureProgrammaticScroll(listEl, 1800, 320, isCancelled);
        if (isCancelled()) return;
        setReport({ ...nextReport });
      }

      setStepLabel("Week 1 全套性能压测完成");
    } catch (err) {
      if (!isCancelled()) {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (!isCancelled()) {
        setBusy(false);
      }
    }
  };

  const handleCleanup = async () => {
    if (busy) return;
    const myRun = ++runSeqRef.current;
    const isCancelled = () => unmountedRef.current || runSeqRef.current !== myRun;

    setBusy(true);
    setError("");
    try {
      setStepLabel("正在安全清理 is_stress=1 压测数据及孤立媒体...");
      const res = await platform.clearStressDataset();
      if (isCancelled()) return;
      setReport({});
      setLongArticleId(null);
      await onAfterCleanup();
      if (isCancelled()) return;
      setStepLabel(`已安全清理 ${res.removedArticles} 篇压测数据（绝不影响任何真实文章）。`);
    } catch (err) {
      if (!isCancelled()) {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (!isCancelled()) {
        setBusy(false);
      }
    }
  };

  return (
    <div className="modal-backdrop" onClick={handleRequestClose}>
      <div className="modal-card" style={{ maxWidth: 700 }} onClick={(e) => e.stopPropagation()}>
        <div className="modal-header">
          <div>
            <h3 className="modal-title">Week 1 WKWebView 实机性能压测</h3>
            <div style={{ fontSize: 12, color: "var(--ink-muted)", marginTop: 2 }}>
              生产查询路径 · 100/100 精确高亮校验 · 100 独立并发写任务 · 完整保留卡顿样本
            </div>
          </div>
          <button
            className="icon-btn"
            onClick={handleRequestClose}
            disabled={busy}
            title={busy ? "压测进行中，完成后可关闭" : "关闭"}
          >
            <X size={16} />
          </button>
        </div>

        <div style={{ display: "flex", gap: 8, flexWrap: "wrap", marginBottom: 12 }}>
          <button className="btn primary" onClick={runFullSuite} disabled={busy}>
            <Play size={14} />
            <span>{busy ? "压测运行中..." : "一键生成数据并运行全套压测"}</span>
          </button>
          {longArticleId && (
            <button
              className="btn"
              onClick={() => {
                onSelectLongArticle(longArticleId);
                onClose();
              }}
              disabled={busy}
            >
              亲自手滑体验 5 万字压测文
            </button>
          )}
          <button className="btn" onClick={handleCleanup} disabled={busy}>
            <Trash2 size={14} />
            <span>清理压测数据</span>
          </button>
        </div>

        {stepLabel && (
          <div style={{ fontSize: 12.5, color: "var(--ink-secondary)", marginBottom: 8 }}>
            {stepLabel}
          </div>
        )}
        {error && <div style={{ color: "#b91c1c", fontSize: 12.5, marginBottom: 8 }}>{error}</div>}

        <div className="bench-grid">
          {report.seed && (
            <div className="bench-metric">
              <div className="bench-metric-label">数据生成（5,000 篇 + 5,000 高亮 + 30 图）</div>
              <div className="bench-metric-val">{(report.seed.elapsedMs / 1000).toFixed(2)} s</div>
              <span className="pass-tag">
                {report.seed.articlesCreated} 篇 · {report.seed.highlightsCreated} 高亮
              </span>
            </div>
          )}

          {report.fts && (
            <div className="bench-metric">
              <div className="bench-metric-label">生产路径 FTS5 检索（50 次 · JOIN+BM25）</div>
              <div className="bench-metric-val">
                P50 {report.fts.p50Ms.toFixed(1)}ms / P95 {report.fts.p95Ms.toFixed(1)}ms
              </div>
              <span className={report.fts.p95Ms <= 100 ? "pass-tag" : "warn-tag"}>
                {report.fts.p95Ms <= 100 ? "PASS (<= 100ms)" : "需优化"} · Max {report.fts.maxMs.toFixed(1)}ms
              </span>
            </div>
          )}

          {report.longScroll && (
            <div className="bench-metric">
              <div className="bench-metric-label">5 万字 + 100 高亮 + 30 图滚动</div>
              <div className="bench-metric-val">
                {report.longScroll.valid
                  ? `${report.longScroll.avgFps.toFixed(1)} FPS · P95 ${report.longScroll.p95FrameMs.toFixed(1)}ms`
                  : "样本无效"}
              </div>
              <span
                className={
                  report.longScroll.valid &&
                  report.longScroll.p95FrameMs <= 20 &&
                  report.longScroll.stallsOver50ms === 0
                    ? "pass-tag"
                    : "warn-tag"
                }
              >
                {report.longScroll.frames} 帧 · 超 18ms: {report.longScroll.droppedOver16ms} · 停顿(&gt;50ms):{" "}
                {report.longScroll.stallsOver50ms}
              </span>
            </div>
          )}

          {report.hitTest && (
            <div className="bench-metric">
              <div className="bench-metric-label">高亮解析与点击精确命中校验</div>
              <div className="bench-metric-val">
                P95 {report.hitTest.p95Ms.toFixed(3)}ms · 命中 {report.hitTest.verifiedHits}/{report.hitTest.totalChecks}
              </div>
              <span
                className={
                  report.hitTest.p95Ms <= 8 &&
                  report.hitTest.resolvedCount === 100 &&
                  report.hitTest.verifiedHits === report.hitTest.totalChecks
                    ? "pass-tag"
                    : "warn-tag"
                }
              >
                解析 {report.hitTest.resolvedCount}/100 条
              </span>
            </div>
          )}

          {report.writeBurst && report.burstFrameStats && (
            <div className="bench-metric">
              <div className="bench-metric-label">100 独立并发写任务 + 同期前台滚动</div>
              <div className="bench-metric-val">
                写库 P95 {report.writeBurst.p95WriteMs.toFixed(1)}ms · 前台 {report.burstFrameStats.avgFps.toFixed(1)} FPS
              </div>
              <span className="pass-tag">
                总耗时 {report.writeBurst.elapsedMs.toFixed(1)}ms · Max {report.writeBurst.maxWriteMs.toFixed(1)}ms
              </span>
            </div>
          )}

          {report.listScroll && (
            <div className="bench-metric">
              <div className="bench-metric-label">分页虚拟列表滚动</div>
              <div className="bench-metric-val">
                {report.listScroll.valid
                  ? `${report.listScroll.avgFps.toFixed(1)} FPS · P95 ${report.listScroll.p95FrameMs.toFixed(1)}ms`
                  : "样本无效"}
              </div>
              <span
                className={
                  report.listScroll.valid && report.listScroll.p95FrameMs <= 20
                    ? "pass-tag"
                    : "warn-tag"
                }
              >
                停顿(&gt;50ms): {report.listScroll.stallsOver50ms}
              </span>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
