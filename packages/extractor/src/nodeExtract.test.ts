import { describe, expect, it } from "vitest";
import { parseHTML } from "linkedom";
import { runGuardedDefuddle } from "./defuddleAdapter.js";
import { extractFullTextFromHtml } from "./nodeExtract.js";
import { chooseCodeFence, htmlToMarkdownWithImages } from "./markdown.js";
import { parseSrcsetCandidates, pickBestSrcsetCandidate } from "./srcset.js";

describe("nodeExtract (Defuddle + linkedom + unified Turndown)", () => {
  it("keeps standalone extraction free of slots, table images and invalid hosts, capped at 30", () => {
    const urls = Array.from({ length: 35 }, (_, i) => "https://cdn.site/real-" + i + ".png");
    const html = `<html><body><article><h1>Standalone</h1>
      <p>${"This article explains several different photographs in detail. ".repeat(12)}</p>
      <table><tr><td>figure<img src="https://cdn.site/table.png"></td></tr></table>
      <img src="https://bad.invalid/x"><img src="https://kuu-inline.invalid/${"a".repeat(32)}/${"0".repeat(38)}">
      ${urls.map(url => `<p><img src="${url}"></p>`).join("")}</article></body></html>`;
    const result = extractFullTextFromHtml(html, "https://blog.site/article");
    expect(result.ok).toBe(true);
    expect(result.slots).toBeUndefined();
    expect(result.imageUrls).toEqual(urls.slice(0, 30));
  });

  it("prefers remote lazy candidates over inline placeholders and keeps inline-only images", () => {
    const inline = "https://kuu-inline.invalid/" + "a".repeat(32) + "/" + "0".repeat(38);
    const { document } = parseHTML(`<html><body>
      <img data-src="${inline}" src="/a.png">
      <img data-url="/b.png" src="${inline}">
      <img data-echo="/c.png">
      <img data-lazy-srcset="${inline} 2x, /d.png 1x">
      <img data-url="${inline}"></body></html>`);
    const result = htmlToMarkdownWithImages(document.body, {
      rssFullText: true, slotPrefix: "KUU" + "1".repeat(32) + "X", baseUrl: "https://cdn.site",
    });
    expect(result.slots?.map(s => s.url)).toEqual([
      "https://cdn.site/a.png", "https://cdn.site/b.png", "https://cdn.site/c.png",
      "https://cdn.site/d.png", inline,
    ]);
  });

  it("keeps only emitted image targets across list fences, prose and table cells", () => {
    const token = "https://kuu-inline.invalid/" + "a".repeat(32) + "/" + "0".repeat(38);
    const { document } = parseHTML(`<html><body>
      <ul><li><pre><code>![sample](https://cdn.site/example.png)</code></pre></li></ul>
      <p>![fake](https://cdn.site/prose.png)</p>
      <img src="https://bad.invalid./x"><img src="https://cdn.site/real.png">
      <table><tr><td>chart<img alt="按下 \` 键\\" src="${token}"></td></tr></table>
    </body></html>`);
    const result = htmlToMarkdownWithImages(document.body, { rssFullText: true });
    expect(result.imageUrls).toEqual(["https://cdn.site/real.png", token]);
    expect(result.markdown).toContain("按下 \\` 键\\\\]");
  });

  it("strips blog nav/toc/footer and keeps clean prose, math, dynamic fences, and angle-bracket image URLs", () => {
    const html = `
      <!doctype html>
      <html>
        <head>
          <title>少楠的松节油 - 笔记系统思考</title>
          <meta property="og:image" content="https://shaonan.blog/cover.jpg" />
        </head>
        <body>
          <header><nav><a href="/">首页</a><a href="/archive">归档</a></nav></header>
          <main>
            <div class="breadcrumbs"><a href="/">Home</a> &raquo; Posts</div>
            <div class="toc"><ul><li><a href="#sec1">目录一</a></li></ul></div>
            <article class="post-content">
              <h1>笔记系统思考</h1>
              <p>我们在信息过载的时代常常收集过多、消化过少。真正有效的阅读器需要把信息流筛选与静心精读彻底分层，避免任何多余的界面噪音干扰注意力。</p>
              <p>这篇文章讨论行内公式 <math display="inline" data-latex="a^2 + b^2 = c^2"><mi>a</mi></math> 以及块级公式：</p>
              <math display="block" data-latex="\\int_0^1 x^2 \\, dx = \\frac{1}{3}"><mi>x</mi></math>
              <p>下图展示整体分层（含特殊括号与签名参数）：</p>
              <p><img src="/assets/diagram(1).png?sig=a%26b&amp;v=2" alt="分层[结构]图" /></p>
              <pre><code class="language-markdown">\`\`\`ts
const formula = "$x + y$";
\`\`\`</code></pre>
            </article>
            <nav class="paginav"><a href="/prev">上一篇</a><a href="/next">下一篇</a></nav>
          </main>
          <footer>Copyright 2026</footer>
        </body>
      </html>
    `;

    const res = extractFullTextFromHtml(html, "https://shaonan.blog/posts/notes/");
    expect(res.ok).toBe(true);
    expect(res.markdown).toContain("我们在信息过载的时代常常收集过多");
    expect(res.markdown).toContain("$a^2 + b^2 = c^2$");
    expect(res.markdown).toContain("$$\n\\int_0^1 x^2 \\, dx = \\frac{1}{3}\n$$");
    expect(res.markdown).toContain("````markdown\n```ts");
    expect(res.markdown).toContain(
      "![分层\\[结构\\]图](<https://shaonan.blog/assets/diagram(1).png?sig=a%26b&v=2>)"
    );
    // Body already has an image, so og:image cover MUST NOT be prepended or occupy image budget
    expect(res.imageUrls).toEqual([
      "https://shaonan.blog/assets/diagram(1).png?sig=a%26b&v=2",
    ]);
    expect(res.markdown).not.toContain("https://shaonan.blog/cover.jpg");
    expect(res.markdown).not.toContain("Copyright 2026");
  });

  it("prepends cover image into BOTH Markdown and imageUrls when extracted body has zero images", () => {
    const html = `
      <!doctype html>
      <html>
        <head>
          <title>无图长文</title>
          <meta property="og:image" content="/og/hero(cover).png?token=abc%261" />
        </head>
        <body>
          <article>
            <h1>无图长文</h1>
            <p>这是一篇没有任何内联配图的深度评论文章，用来验证桌面端 RSS 语义：仅在正文零图片时，才将封面图同时写入 Markdown 顶部与图片缓存候选列表。</p>
            <p>第二段补充充足字数，确保通过正文质量闸门且不会误判为摘要或导航页，从而稳定升级到完整版本。</p>
          </article>
        </body>
      </html>
    `;

    const bodyOnly = extractFullTextFromHtml(html, "https://example.com/posts/no-img", {
      allowMetadataCover: false,
    });
    expect(bodyOnly.ok).toBe(true);
    expect(bodyOnly.imageUrls).toEqual([]);
    expect(bodyOnly.markdown).not.toContain("/og/hero");

    const res = extractFullTextFromHtml(html, "https://example.com/posts/no-img");
    expect(res.ok).toBe(true);
    expect(res.imageUrls).toEqual(["https://example.com/og/hero(cover).png?token=abc%261"]);
    expect(res.markdown.startsWith("![](<https://example.com/og/hero(cover).png?token=abc%261>)\n\n")).toBe(
      true
    );
  });

  it("prevents ghost images inside tables, code blocks, and math containers", () => {
    const html = `
      <div id="root">
        <p>正文段落说明。</p>
        <table>
          <thead><tr><th>列一</th><th>列二</th></tr></thead>
          <tbody>
            <tr><td><img src="https://example.com/in-table.png" alt="表内图" />表格文字</td><td>数值 1</td></tr>
            <tr><td>第二行</td><td>数值 2</td></tr>
          </tbody>
        </table>
        <pre><code><img src="https://example.com/in-code.png" />const a = 1;</code></pre>
        <p><img src="https://example.com/real.png" alt="正文图" /></p>
      </div>
    `;

    const converted = htmlToMarkdownWithImages(html, { baseUrl: "https://example.com/" });
    expect(converted.imageUrls).toEqual(["https://example.com/real.png"]);
    expect(converted.markdown).not.toContain("in-table.png");
    expect(converted.markdown).not.toContain("in-code.png");
    expect(converted.markdown).toContain("![正文图](<https://example.com/real.png>)");
  });

  it("enforces hard table budgets on adversarial wide/tall sparse tables without OOM", () => {
    const rows: string[] = [];
    // First row with 80 columns, followed by 300 single-column rows
    const wideCells = Array.from({ length: 80 }, (_, i) => `<td>C${i}</td>`).join("");
    rows.push(`<tr>${wideCells}</tr>`);
    for (let r = 0; r < 300; r++) {
      rows.push(`<tr><td>Row ${r}</td></tr>`);
    }
    const html = `<table>${rows.join("")}</table>`;

    const converted = htmlToMarkdownWithImages(html);
    const lines = converted.markdown.split("\n").filter((l) => l.startsWith("|"));
    // Header + separator + <= 99 data rows (MAX_TABLE_ROWS = 100 total rows => <= 101 lines)
    expect(lines.length).toBeLessThanOrEqual(101);
    // Column count capped at MAX_TABLE_COLS = 20 => 21 pipes per line
    const headerPipes = (lines[0].match(/\|/g) || []).length;
    expect(headerPipes).toBe(21);
  });

  it("handles Substack/Cloudinary commas in srcset and <picture> source candidates", () => {
    const srcset =
      "https://substackcdn.com/image/fetch/w_424,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fexample.com%2Fa.png 424w, " +
      "https://substackcdn.com/image/fetch/w_1456,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fexample.com%2Fa.png 1456w, " +
      "https://substackcdn.com/image/fetch/w_2400,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fexample.com%2Fa.png 2400w";

    const candidates = parseSrcsetCandidates(srcset);
    expect(candidates).toHaveLength(3);
    expect(pickBestSrcsetCandidate(srcset)).toBe(
      "https://substackcdn.com/image/fetch/w_1456,c_limit,f_auto,q_auto:good,fl_progressive:steep/https%3A%2F%2Fexample.com%2Fa.png"
    );

    const html = `
      <!doctype html>
      <html>
        <head><title>Picture Test</title><base href="https://cdn.example.com/blog/" /></head>
        <body>
          <article>
            <h1>Picture & Base URL Test</h1>
            <p>第一段足够长的中文内容，确保 Defuddle 正常抽取正文容器，同时测试相对路径与 picture 高清图候选解析逻辑是否正确。</p>
            <p>第二段继续说明技术细节，保障字数和段落密度稳定通过质量闸门。</p>
            <picture>
              <source type="image/webp" srcset="img/small.webp 400w, img/hero.webp 1200w" />
              <img src="img/tiny.jpg" alt="高清图" />
            </picture>
          </article>
        </body>
      </html>
    `;

    const res = extractFullTextFromHtml(html, "https://example.com/posts/pic");
    expect(res.ok).toBe(true);
    expect(res.imageUrls).toEqual(["https://cdn.example.com/blog/img/hero.webp"]);
    expect(res.markdown).toContain("![高清图](<https://cdn.example.com/blog/img/hero.webp>)");
  });

  it("rejects navigation/link-dump pages and allows clean body-only essays", () => {
    const navDump = `
      <!doctype html>
      <html>
        <head><title>Menu</title></head>
        <body>
          <nav>
            <a href="/1">Link One Long Title</a>
            <a href="/2">Link Two Long Title</a>
            <a href="/3">Link Three Long Title</a>
            <a href="/4">Link Four Long Title</a>
            <a href="/5">Link Five Long Title</a>
            <a href="/6">Link Six Long Title</a>
            <a href="/7">Link Seven Long Title</a>
            <a href="/8">Link Eight Long Title</a>
            <a href="/9">Link Nine Long Title</a>
            <a href="/10">Link Ten Long Title</a>
          </nav>
          <footer><a href="/privacy">Privacy Policy</a> <a href="/terms">Terms of Service</a></footer>
        </body>
      </html>
    `;
    const rejected = extractFullTextFromHtml(navDump, "https://example.com/nav");
    expect(rejected.ok).toBe(false);

    const cleanBodyEssay = `
      <!doctype html>
      <html>
        <head><title>Simple Essay</title></head>
        <body>
          <h1>极简纯 HTML 随笔</h1>
          <p>很多独立技术博客并不使用复杂的 article 标签，而是直接在 body 下输出干净的段落文字，这种页面本身就是非常高质量的正文。</p>
          <p>我们的质量闸门必须区分真正的导航链接堆砌与朴素的纯段落文章，避免误伤这类高质量的个人博客。</p>
        </body>
      </html>
    `;
    const accepted = extractFullTextFromHtml(cleanBodyEssay, "https://example.com/essay");
    expect(accepted.ok).toBe(true);
    expect(accepted.markdown).toContain("很多独立技术博客并不使用复杂的");
  });

  it("picks dynamic code fence length longer than any backtick run inside code", () => {
    expect(chooseCodeFence("const x = 1;")).toBe("```");
    expect(chooseCodeFence("```js\nconst x = 1;\n```")).toBe("````");
    expect(chooseCodeFence("````md\ninner\n````")).toBe("`````");
  });

  it("extracts WeChat and Zhihu pages in linkedom and attaches Defuddle private error hooks", () => {
    const wxHtml = `
      <!doctype html>
      <html>
        <head><title>微信全文</title></head>
        <body>
          <h1 id="activity-name">深度阅读与克制设计</h1>
          <div id="js_content" style="visibility:hidden;">
            <p>微信公众号文章往往使用 data-src 懒加载并包含扫码页脚，需要经过共享预处理器规范化后再进入 Defuddle 抽取流程。</p>
            <p>第二段继续保证正文长度，并附带一张传统 http 微信配图，验证自动升级为 https 并进入同一套候选列表。</p>
            <img data-src="http://mmbiz.qpic.cn/mmbiz_jpg/xyz/640?wx_fmt=jpeg" src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" alt="微信图" />
          </div>
          <div class="qr_code_pc">扫码关注公众号</div>
        </body>
      </html>
    `;
    const wxRes = extractFullTextFromHtml(wxHtml, "https://mp.weixin.qq.com/s/test123");
    expect(wxRes.ok).toBe(true);
    expect(wxRes.markdown).toContain("微信公众号文章往往使用");
    expect(wxRes.markdown).not.toContain("扫码关注公众号");
    expect(wxRes.imageUrls).toEqual(["https://mmbiz.qpic.cn/mmbiz_jpg/xyz/640?wx_fmt=jpeg"]);

    const zhihuHtml = `
      <!doctype html>
      <html>
        <head><title>知乎专栏</title></head>
        <body>
          <article>
            <h1>知乎链接解包测试</h1>
            <p>本文测试知乎外链重定向解包：<a href="https://link.zhihu.com/?target=https%3A%2F%2Fexample.org%2Fsearch%3Fq%3Da%2526b%26p%3D1">参考链接</a>，不能发生二次解码破坏签名参数。</p>
            <p>同时补充一段足够长的正文确保通过内容质量闸门，并附带高清原图属性测试。</p>
            <img data-original="https://picx.zhimg.com/v2-abc.jpg" src="data:image/svg+xml;base64,PHN2Zz4=" alt="知乎原图" />
          </article>
        </body>
      </html>
    `;
    const zhRes = extractFullTextFromHtml(zhihuHtml, "https://zhuanlan.zhihu.com/p/999");
    expect(zhRes.ok).toBe(true);
    expect(zhRes.markdown).toContain("https://example.org/search?q=a%26b&p=1");
    expect(zhRes.imageUrls).toEqual(["https://picx.zhimg.com/v2-abc.jpg"]);

    // Verify private hooks attach cleanly on pinned defuddle@0.19.13
    const dom = parseHTML("<!doctype html><html><body><article><p>Hello world paragraph text long enough for parsing.</p></article></body></html>");
    const doc = dom.document as unknown as Document;
    const guarded = runGuardedDefuddle(doc, "https://example.com/hook-check");
    expect(guarded.privateHooksAttached).toBe(true);
    expect(guarded.hadInternalError).toBe(false);
    expect(guarded.usedFallbackResponse).toBe(false);
  });

  it("rejects pure 12-item <ul><li><a> link-directory pages (P1-1)", () => {
    const items = Array.from(
      { length: 12 },
      (_, i) =>
        `<li><a href="/post/${i + 1}">深入理解分布式系统与本地优先阅读器架构设计第${i + 1}篇专题文章标题</a></li>`
    ).join("\n");
    const html = `
      <!doctype html>
      <html>
        <head><title>文章归档目录</title></head>
        <body>
          <main><article><ul>${items}</ul></article></main>
        </body>
      </html>
    `;
    const res = extractFullTextFromHtml(html, "https://example.com/archive");
    expect(res.ok).toBe(false);
  });

  it("resolves relative <base href> once without duplication and keeps original hostname for site preprocessors (P1-4)", () => {
    const html = `
      <!doctype html>
      <html>
        <head>
          <title>Relative Base</title>
          <base href="assets/" />
        </head>
        <body>
          <article>
            <h1>相对 Base 测试</h1>
            <p>这是一段用于验证相对路径 base href 不会被重复拼接两次的完整文章段落内容，字数充足以确保正常抽取。</p>
            <p>第二段附带一张相对路径图片：<img src="hero.jpg" alt="封面" /></p>
          </article>
        </body>
      </html>
    `;
    const res = extractFullTextFromHtml(html, "https://example.com/posts/a");
    expect(res.ok).toBe(true);
    expect(res.imageUrls).toEqual(["https://example.com/posts/assets/hero.jpg"]);
    expect(res.markdown).toContain("https://example.com/posts/assets/hero.jpg");
    expect(res.markdown).not.toContain("assets/assets/");
  });

  it("handles P2-1/P2-2/P2-3/P2-4/P2-5 boundaries (no global mutation, truncated image pruning, AVIF skip, blank.gif lazy src, empty/data-formula math)", () => {
    // P2-1: globalThis.getComputedStyle must not be written by extractFullTextFromHtml
    const hadGlobalGcs = Object.prototype.hasOwnProperty.call(globalThis, "getComputedStyle");

    // P2-3 + P2-4 + P2-5 combined article
    const html = `
      <!doctype html>
      <html>
        <head><title>边界综合测试</title></head>
        <body>
          <article>
            <h1>边界综合测试</h1>
            <p>正文段落包含空内容标准公式 <math data-latex="E=mc^2" display="inline"></math>，以及知乎图片公式 <img data-formula="a^2+b^2=c^2" src="https://www.zhihu.com/equation?tex=a" /> 和 span 公式 <span data-formula="\\alpha+\\beta"></span>。</p>
            <p>第二段测试懒加载占位图（src 为 blank.gif 但有真实 data-src）与 picture 中 AVIF 跳过、保留 JPEG 候选。</p>
            <p><img src="https://example.com/blank.gif" data-src="https://example.com/lazy-real.jpg" alt="懒加载真图" /></p>
            <p><math data-latex="x+1" display="inline"></math></p>
            <picture>
              <source type="image/avif" srcset="https://example.com/unsupported.avif 1200w" />
              <source srcset="https://example.com/untyped.avif 1200w" />
              <img src="https://example.com/supported.jpg" alt="兼容图" />
            </picture>
          </article>
        </body>
      </html>
    `;
    const res = extractFullTextFromHtml(html, "https://example.com/edge");
    expect(res.ok).toBe(true);
    expect(Object.prototype.hasOwnProperty.call(globalThis, "getComputedStyle")).toBe(hadGlobalGcs);
    expect(res.markdown).toContain("$E=mc^2$");
    expect(res.markdown).toContain("$a^2+b^2=c^2$");
    expect(res.markdown).toContain("$\\alpha+\\beta$");
    expect(res.markdown).toContain("$x+1$");
    expect(res.imageUrls).toEqual([
      "https://example.com/lazy-real.jpg",
      "https://example.com/supported.jpg",
    ]);
    expect(res.markdown).not.toContain("unsupported.avif");
    expect(res.markdown).not.toContain("untyped.avif");
    expect(res.markdown).not.toContain("zhihu.com/equation");

    // P2-2 + P2-1(R3): Truncating Markdown must prune cut-off images even if the same URL
    // appears inside a fenced code block, a blockquote-nested fence, or inline code
    const truncHtml = [
      `<div>`,
      `<pre><code>![](&lt;https://example.com/cutoff.jpg&gt;)</code></pre>`,
      `<blockquote><pre><code>![](&lt;https://example.com/cutoff.jpg&gt;)</code></pre></blockquote>`,
      `<p>行内代码 <code>![](&lt;https://example.com/cutoff.jpg&gt;)</code></p>`,
      `<p><img src="https://example.com/first.jpg" /></p>`,
      `<p>${"B".repeat(500)}</p>`,
      `<p><img src="https://example.com/cutoff.jpg" /></p>`,
      `</div>`,
    ].join("");
    const truncated = htmlToMarkdownWithImages(truncHtml, { maxMarkdownBytes: 380 });
    expect(truncated.imageUrls).toEqual(["https://example.com/first.jpg"]);

    // P1-2(R3) + P1-1(R4): Truncated alt backslashes AND thousands of unclosed `![](<` targets
    // on one line must scan strictly in O(n), and a valid image after a malformed destination is kept.
    const slashAlt = "\\".repeat(8000);
    const slashHtml = `<div><p><img src="https://example.com/a.jpg" alt="${slashAlt}" /></p><p>${"X".repeat(2000)}</p></div>`;
    const t0 = performance.now();
    const slashRes = htmlToMarkdownWithImages(slashHtml, { maxMarkdownBytes: 4000 });
    expect(performance.now() - t0).toBeLessThan(500);
    expect(slashRes.imageUrls).toEqual([]);

    const unclosedTargets = "![](<".repeat(6000);
    const unclosedHtml = `<div><p><math data-latex="${unclosedTargets}"></math> <img src="https://example.com/after-bad.jpg" alt="ok" /></p><p><math data-latex="![](<https://bad.example/x"></math><img src="https://example.com/adjacent-real.jpg" alt="下一页(&gt;) A-&gt;B &lt;tag&gt; [photo] caption" /></p><p><img src="https://example.com/a.jpg?label=![demo]" alt="bang" /></p><p>${"Y".repeat(3000)}</p></div>`;
    const t1 = performance.now();
    const unclosedRes = htmlToMarkdownWithImages(unclosedHtml, { maxMarkdownBytes: 31800 });
    expect(performance.now() - t1).toBeLessThan(500);
    expect(unclosedRes.imageUrls).toEqual([
      "https://example.com/after-bad.jpg",
      "https://example.com/adjacent-real.jpg",
      "https://example.com/a.jpg?label=![demo]",
    ]);
  });
});
