import { describe, expect, it } from "vitest";
import { canonicalizeUrl, estimateReadingStats } from "./url.js";

describe("canonicalizeUrl", () => {
  it("strips tracking params and ordinary fragments while preserving meaningful params & SPA hash routes", () => {
    const result = canonicalizeUrl(
      "https://Example.com/posts/zen-reading/?utm_source=twitter&version=2&b=2&a=1&fbclid=xyz#section-1"
    );
    expect(result).toBe("https://example.com/posts/zen-reading?a=1&b=2&version=2");

    const spa = canonicalizeUrl("https://docs.example.com/app/#/guide/v2?utm_medium=social");
    expect(spa).toBe("https://docs.example.com/app#/guide/v2?utm_medium=social");
  });

  it("normalizes WeChat article URLs keeping only essential identity params", () => {
    const result = canonicalizeUrl(
      "https://mp.weixin.qq.com/s?__biz=MzA1&mid=2650&idx=1&sn=abcd&chksm=999&scene=21&mpshare=1#rd"
    );
    expect(result).toBe("https://mp.weixin.qq.com/s?__biz=MzA1&idx=1&mid=2650&sn=abcd");
  });

  it("rejects non-http protocols", () => {
    expect(() => canonicalizeUrl("javascript:alert(1)")).toThrow(/Unsupported URL protocol/);
    expect(() => canonicalizeUrl("file:///etc/passwd")).toThrow(/Unsupported URL protocol/);
  });
});

describe("estimateReadingStats", () => {
  it("counts mixed CJK and English words accurately", () => {
    const stats = estimateReadingStats("# 标题\n这是一段用于测试中文阅读字数的示例，with five English words.");
    expect(stats.wordCount).toBe(23);
    expect(stats.readingTimeMin).toBe(1);
  });

  it("matches Rust url_norm::estimate_reading_stats and ignores standalone Chinese/ASCII punctuation (P2-2)", () => {
    expect(estimateReadingStats("摘要").wordCount).toBe(2);
    expect(estimateReadingStats(`摘要${"甲，乙。".repeat(6)}`).wordCount).toBe(14);
    expect(estimateReadingStats("，。！？、；：“”（）—….,!?;:()").wordCount).toBe(0);
    expect(estimateReadingStats("Rust2026与TypeScript5.8测试").wordCount).toBe(6);
  });
});
