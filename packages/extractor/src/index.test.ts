// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { extractArticleFromDocument } from "./index.js";

function parseHtml(html: string): Document {
  return new DOMParser().parseFromString(html, "text/html");
}

describe("extractArticleFromDocument", () => {
  it("extracts WeChat article without mutating source DOM and fixes data-src images", () => {
    const html = `
      <!doctype html>
      <html>
        <head><title>微信测试</title></head>
        <body>
          <h1 id="activity-name">禅意阅读与信息降噪</h1>
          <a id="js_name">空山札记</a>
          <em id="publish_time">2026-12-27</em>
          <div id="js_content" style="visibility: hidden;">
            <p>信息过载的时代，真正稀缺的是安静阅读的场域。我们需要把海量订阅和深度思考分离开来，让每一次阅读都像翻开一页纸书。</p>
            <p>好的工具应当克制、轻量、本地优先，不制造额外噪音，也绝不丢失你划下的每一条笔记。</p>
            <img data-src="http://mmbiz.qpic.cn/mmbiz_png/abc123/640?wx_fmt=png" src="data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=" alt="纸感示意图" />
          </div>
          <div class="qr_code_pc">扫码关注</div>
        </body>
      </html>
    `;
    const url =
      "https://mp.weixin.qq.com/s?__biz=MzA1&mid=100&idx=1&sn=xyz&chksm=999&scene=21#rd";
    const doc = parseHtml(html);
    const origImgSrc = doc.querySelector("img")?.getAttribute("src");

    const result = extractArticleFromDocument(doc, { url });

    // Original DOM must stay untouched
    expect(doc.querySelector("img")?.getAttribute("src")).toBe(origImgSrc);

    expect(result.canonicalUrl).toBe(
      "https://mp.weixin.qq.com/s?__biz=MzA1&idx=1&mid=100&sn=xyz"
    );
    expect(result.payload.title).toBe("禅意阅读与信息降噪");
    expect(result.payload.author).toBe("空山札记");
    expect(result.payload.siteName).toBe("微信公众号");
    expect(result.payload.contentMarkdown).toContain("信息过载的时代");
    expect(result.payload.contentMarkdown).not.toContain("扫码关注");
    expect(result.payload.images).toHaveLength(1);
    expect(result.payload.images?.[0].originalUrl).toBe(
      "https://mmbiz.qpic.cn/mmbiz_png/abc123/640?wx_fmt=png"
    );
  });

  it("unwraps Zhihu redirect links without double-decoding and preserves code blocks", () => {
    const html = `
      <!doctype html>
      <html>
        <head><title>Rust 与 SQLite</title></head>
        <body>
          <article>
            <h1>Rust 与 SQLite 并发实践</h1>
            <p>推荐阅读 <a href="https://link.zhihu.com/?target=https%3A%2F%2Fsqlite.org%2Fsearch%3Fq%3Dwal%2526mode%26lang%3Dzh">SQLite WAL 文档</a>，在本地桌面应用中表现极佳。</p>
            <p>将写入聚合到单写入线程，读连接走连接池，可以有效降低尾延迟并保持前端渲染流畅。</p>
            <pre><code class="language-rust">fn main() { println!("kuu"); }</code></pre>
          </article>
        </body>
      </html>
    `;
    const url = "https://zhuanlan.zhihu.com/p/123456?utm_source=wechat";
    const doc = parseHtml(html);

    const result = extractArticleFromDocument(doc, { url });

    expect(result.canonicalUrl).toBe("https://zhuanlan.zhihu.com/p/123456");
    // Preserves inner %26 without corrupting target query parameters
    expect(result.payload.contentMarkdown).toContain(
      "https://sqlite.org/search?q=wal%26mode&lang=zh"
    );
    expect(result.payload.contentMarkdown).toContain("```rust");
  });

  it("preserves full 60-image clip budget for browser extension (45 images all kept, P1-3)", () => {
    const imgsHtml = Array.from(
      { length: 45 },
      (_, i) =>
        `<p>第 ${i + 1} 张高清配图说明文字，保证正文充分丰富。</p><p><img src="https://cdn.example.com/gallery/pic-${i + 1}.jpg" alt="图 ${i + 1}" /></p>`
    ).join("\n");
    const html = `<!doctype html><html><head><title>长图集</title></head><body><article><h1>长图集</h1>${imgsHtml}</article></body></html>`;
    const doc = parseHtml(html);

    const result = extractArticleFromDocument(doc, { url: "https://example.com/gallery" });
    expect(result.payload.images).toHaveLength(45);
    expect(result.imageCount).toBe(45);
    expect(result.payload.images?.[44].originalUrl).toBe(
      "https://cdn.example.com/gallery/pic-45.jpg"
    );

    // P2-1: 60 body images + separate og:image MUST remain capped at 60 without displacing body image #60
    const sixtyImgs = Array.from(
      { length: 60 },
      (_, i) =>
        `<p>图片 ${i + 1} 描述段落文字。</p><p><img src="https://cdn.example.com/g60/pic-${i + 1}.jpg" alt="图 ${i + 1}" /></p>`
    ).join("\n");
    const html60 = `<!doctype html><html><head><title>60图</title><meta property="og:image" content="https://cdn.example.com/g60/og-cover.jpg" /></head><body><article><h1>60图</h1>${sixtyImgs}</article></body></html>`;
    const res60 = extractArticleFromDocument(parseHtml(html60), { url: "https://example.com/g60" });
    expect(res60.payload.images).toHaveLength(60);
    expect(res60.payload.images?.[59].originalUrl).toBe("https://cdn.example.com/g60/pic-60.jpg");
  });
});
