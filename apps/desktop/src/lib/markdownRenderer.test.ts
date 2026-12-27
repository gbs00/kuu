// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { renderArticleMarkdown } from "./markdownRenderer.js";

describe("renderArticleMarkdown", () => {
  it("renders KaTeX math, extracts TOC, indexes paragraphs, rewrites cached media, and blocks uncached remote images", () => {
    const md = `# 标题一

正文段落，含公式 $E = mc^2$ 和 $a + b = c$。

## 标题二

![已缓存配图](https://example.com/pic.jpg)

![未缓存外链图](https://evil.example.com/tracker.png)

\`\`\`rust
fn kuu() {}
\`\`\`
`;

    const rendered = renderArticleMarkdown(md, {
      "https://example.com/pic.jpg": {
        sha256: "a".repeat(64),
        originalUrl: "https://example.com/pic.jpg",
        mimeType: "image/jpeg",
        width: 1200,
        height: 600,
        previewUrl: `kuu-media://localhost/preview/${"a".repeat(64)}`,
        originalLocalUrl: `kuu-media://localhost/original/${"a".repeat(64)}`,
        picgoUrl: null,
      },
    });

    expect(rendered.toc).toHaveLength(2);
    expect(rendered.toc[0].text).toBe("标题一");
    expect(rendered.toc[1].level).toBe(2);
    expect(rendered.html).toContain("katex");
    expect(rendered.html).toContain(`kuu-media://localhost/preview/${"a".repeat(64)}`);
    expect(rendered.html).toContain('width="1200"');
    expect(rendered.html).toContain('data-p-idx="0"');

    // Uncached remote image MUST NOT appear as <img src="https://..."> and MUST be a zero-text-node <span>
    const parsed = new DOMParser().parseFromString(rendered.html, "text/html");
    const imgs = Array.from(parsed.querySelectorAll("img"));
    expect(imgs).toHaveLength(1);
    expect(imgs[0].getAttribute("src")).toContain("kuu-media://localhost/preview/");
    const placeholder = parsed.querySelector(".kuu-img-placeholder");
    expect(placeholder).not.toBeNull();
    expect(placeholder?.tagName.toLowerCase()).toBe("span");
    expect(placeholder?.textContent).toBe("");
    expect(placeholder?.childNodes).toHaveLength(0);
    expect(placeholder?.getAttribute("data-placeholder-label")).toContain("未缓存外链图");
    expect(placeholder?.getAttribute("aria-label")).toContain("未缓存外链图");
  });

  it("strips dangerous XSS payloads", () => {
    const rendered = renderArticleMarkdown(
      `<script>alert(1)</script>[bad](javascript:alert(2))<img src=x onerror=alert(3)>`,
      {}
    );
    const parsed = new DOMParser().parseFromString(rendered.html, "text/html");
    expect(parsed.querySelector("script")).toBeNull();
    expect(parsed.querySelector('a[href^="javascript:"]')).toBeNull();
    expect(parsed.querySelector("[onerror]")).toBeNull();
  });

  it("hides duplicate leading H1 matching article title without shifting data-p-idx, unless title has a highlight", () => {
    const md = `# 欢迎来到 Kuu\n\n第一段\n\n## 小节`;
    const rendered = renderArticleMarkdown(md, {}, "欢迎来到 Kuu");
    const parsed = new DOMParser().parseFromString(rendered.html, "text/html");
    expect(parsed.querySelector('h1.kuu-dup-h1[data-p-idx="0"]')).not.toBeNull();
    expect(parsed.querySelector('p[data-p-idx="1"]')?.textContent).toBe("第一段");
    expect(rendered.toc).toHaveLength(1);
    expect(rendered.toc[0].text).toBe("小节");

    // When a highlight exists on paragraph 0, keep H1 visible so existing highlights remain accessible
    const preserved = renderArticleMarkdown(md, {}, "欢迎来到 Kuu", true);
    const parsedPreserved = new DOMParser().parseFromString(preserved.html, "text/html");
    expect(parsedPreserved.querySelector("h1.kuu-dup-h1")).toBeNull();
    expect(parsedPreserved.querySelector('h1[data-p-idx="0"]')).not.toBeNull();
  });

  it("matches mediaMap for URLs containing parentheses and encoded characters (P2-3)", () => {
    const hash1 = "1".repeat(64);
    const hash2 = "2".repeat(64);
    const hash3 = "3".repeat(64);
    const md = [
      `![带括号图](<https://example.com/a(1).jpg>)`,
      ``,
      `![编码括号图](https://example.com/b%282%29.jpg)`,
      ``,
      `![含空格括号图](<https://example.com/my photo (3).jpg>)`,
    ].join("\n");

    const rendered = renderArticleMarkdown(md, {
      "https://example.com/a(1).jpg": {
        sha256: hash1,
        originalUrl: "https://example.com/a(1).jpg",
        mimeType: "image/jpeg",
        width: 800,
        height: 600,
        previewUrl: `kuu-media://localhost/preview/${hash1}`,
        originalLocalUrl: `kuu-media://localhost/original/${hash1}`,
        picgoUrl: null,
      },
      "https://example.com/b(2).jpg": {
        sha256: hash2,
        originalUrl: "https://example.com/b(2).jpg",
        mimeType: "image/jpeg",
        width: 640,
        height: 480,
        previewUrl: `kuu-media://localhost/preview/${hash2}`,
        originalLocalUrl: `kuu-media://localhost/original/${hash2}`,
        picgoUrl: null,
      },
      "https://example.com/my photo (3).jpg": {
        sha256: hash3,
        originalUrl: "https://example.com/my photo (3).jpg",
        mimeType: "image/jpeg",
        width: 1024,
        height: 768,
        previewUrl: `kuu-media://localhost/preview/${hash3}`,
        originalLocalUrl: `kuu-media://localhost/original/${hash3}`,
        picgoUrl: null,
      },
    });

    const parsed = new DOMParser().parseFromString(rendered.html, "text/html");
    const imgs = Array.from(parsed.querySelectorAll("img.kuu-img"));
    expect(imgs).toHaveLength(3);
    expect(parsed.querySelector(".kuu-img-placeholder")).toBeNull();
    expect(imgs[0].getAttribute("src")).toBe(`kuu-media://localhost/preview/${hash1}`);
    expect(imgs[1].getAttribute("src")).toBe(`kuu-media://localhost/preview/${hash2}`);
    expect(imgs[2].getAttribute("src")).toBe(`kuu-media://localhost/preview/${hash3}`);
  });

  it("protects nested 3-backtick markdown and math inside dynamic 4-backtick fences from KaTeX", () => {
    const md = [
      "外层行内公式 $E = mc^2$ 应当正常渲染。",
      "",
      "````markdown",
      "```ts",
      "const inline = '$a + b$';",
      "```",
      "嵌套在四反引号中的 $x + y$ 和 $$a^2 + b^2 = c^2$$ 绝不能被 KaTeX 渲染。",
      "````",
      "",
      "代码块之后的公式 $c = 1$ 仍正常渲染。",
    ].join("\n");

    const rendered = renderArticleMarkdown(md, {});
    const parsed = new DOMParser().parseFromString(rendered.html, "text/html");
    const codeBlock = parsed.querySelector("pre.kuu-code code");
    expect(codeBlock).not.toBeNull();
    expect(codeBlock?.querySelector(".katex")).toBeNull();
    expect(codeBlock?.textContent).toContain("$a + b$");
    expect(codeBlock?.textContent).toContain("$x + y$");
    expect(codeBlock?.textContent).toContain("$$a^2 + b^2 = c^2$$");

    // Outer paragraphs still render KaTeX
    const paragraphs = Array.from(parsed.querySelectorAll("p"));
    expect(paragraphs[0]?.querySelector(".katex")).not.toBeNull();
    expect(paragraphs[paragraphs.length - 1]?.querySelector(".katex")).not.toBeNull();
  });

  it("protects blockquote-nested fences and inline code spans with longer inner backtick runs from KaTeX (P2-6)", () => {
    const md = [
      "> ````markdown",
      "> ```js",
      "> const quoted = '$q + 1$';",
      "> ```",
      "> ````",
      "",
      "行内单反引号包裹双反引号：`prefix ``$inner$`` suffix`，后面真实公式 $z = 2$。",
    ].join("\n");

    const rendered = renderArticleMarkdown(md, {});
    const parsed = new DOMParser().parseFromString(rendered.html, "text/html");
    const quotedCode = parsed.querySelector("blockquote pre.kuu-code code");
    expect(quotedCode).not.toBeNull();
    expect(quotedCode?.querySelector(".katex")).toBeNull();
    expect(quotedCode?.textContent).toContain("$q + 1$");

    const inlineCode = parsed.querySelector("p code");
    expect(inlineCode).not.toBeNull();
    expect(inlineCode?.querySelector(".katex")).toBeNull();
    expect(inlineCode?.textContent).toContain("$inner$");

    const p = parsed.querySelector("p");
    expect(p?.querySelector(".katex")).not.toBeNull();
  });

  it("handles adversarial unmatched backticks and deeply nested blockquotes in linear time (P1-2)", () => {
    const deepQuote = `${"> ".repeat(200)}plain text without fence`;
    // Strictly distinct unmatched backtick run lengths (1..300 => zero pairs ever match!)
    const unmatchedRuns = Array.from({ length: 300 }, (_, i) => "`".repeat(i + 1) + "x").join(" ");
    const md = `${deepQuote}\n\n${unmatchedRuns}\n\n正常公式 $a + b = c$`;

    const t0 = performance.now();
    const rendered = renderArticleMarkdown(md, {});
    const elapsedMs = performance.now() - t0;

    expect(elapsedMs).toBeLessThan(500);
    expect(rendered.html).toContain("katex");
  });
});
