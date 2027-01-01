// @vitest-environment jsdom
import { renderToStaticMarkup } from "react-dom/server";
import { expect, it, vi } from "vitest";
import { createWebMockPlatformAdapter } from "../adapters/platform";
import { ArticleList } from "./ArticleList.js";
import { Sidebar } from "./Sidebar.js";

it("keeps clip and settings actions without a stress benchmark entry", () => {
  const host = document.createElement("div");
  host.innerHTML = renderToStaticMarkup(
    <Sidebar
      active="inbox"
      onSelect={vi.fn()}
      ingestStatus={null}
      onOpenQuickClip={vi.fn()}
      onOpenSettings={vi.fn()}
    />
  );
  const labels = Array.from(host.querySelectorAll("button"), (button) => button.textContent);
  expect(labels).toContain("手动剪存");
  expect(labels.slice(-3)).toEqual(["手动剪存", "回收站", "设置"]);
  expect(labels).toContain("设置");
  expect(host.textContent).not.toContain("性能压测");
});

it.each([false, true])("shows only the article count in the list header (embedded=%s)", (embedded) => {
  const host = document.createElement("div");
  const page = { items: [], totalCount: 37, hasMore: true, elapsedMs: 12.3 };
  host.innerHTML = renderToStaticMarkup(
    <ArticleList
      {...page}
      embedded={embedded}
      selectedId={null}
      search=""
      loading={false}
      onSearchChange={vi.fn()}
      onSelect={vi.fn()}
      onLoadMore={vi.fn()}
    />
  );
  expect(host.querySelector(".search-meta")?.textContent).toBe("共 37 篇");
  expect(host.textContent).not.toMatch(/耗时|ms/i);
});

vi.mock("@tanstack/react-virtual", () => ({
  useVirtualizer: ({ count }: { count: number }) => ({
    getVirtualItems: () => count ? [{ index: 0, start: 0 }] : [],
    getTotalSize: () => 116,
    measureElement: vi.fn(),
  }),
}));

it("shows clipped vs published dates, full source title and contextual RSS badges", async () => {
  const mock = createWebMockPlatformAdapter();
  const { article } = await mock.createClip({
    url: "https://example.org/test",
    siteName: "很长的来源名称".repeat(12),
    title: "无标题文章",
    contentMarkdown: "第一句。第二句。",
  });
  const host = document.createElement("div");
  const render = (embedded: boolean, rssOnly: boolean, manual = false) => {
    const item = { ...article, sourceType: manual ? "manual" as const : "rss" as const,
      clippedAt: new Date(2021, 2, 4).getTime(), publishedAt: "2020-01-02" };
    host.innerHTML = renderToStaticMarkup(
      <ArticleList items={[item]} totalCount={1} hasMore={false} selectedId={item.id}
        loading={false} search="" onSearchChange={vi.fn()} onSelect={vi.fn()} onLoadMore={vi.fn()}
        embedded={embedded} rssOnly={rssOnly} />
    );
  };
  render(false, false);
  expect(host.querySelector(".article-row-title")?.textContent).toBe("第一句。");
  expect(host.querySelector(".article-source")?.getAttribute("title")).toBe(article.siteName);
  expect(host.querySelector(".article-row-meta")?.textContent).toContain("2021-03-04");
  expect(host.querySelector(".source-badge-rss")?.textContent).toBe("RSS");
  render(true, true);
  expect(host.querySelector(".source-badge-rss")).toBeNull();
  expect(host.querySelector(".article-row-meta")?.textContent).toContain("2020-01-02");
  render(true, false, true);
  expect(host.querySelector(".source-badge-rss")?.textContent).toBe("剪存");
});

async function loadTheme() {
  // Vitest stubs CSS imports. Load the actual stylesheet into jsdom.
  const { readFileSync } = await vi.importActual<{
    readFileSync(path: string, encoding: "utf8"): string;
  }>("node:fs");
  return readFileSync("src/styles/theme.css", "utf8").replace(/^@import .*$/gm, "");
}

function luminance([red, green, blue]: number[]) {
  const [r, g, b] = [red, green, blue].map((value) => {
    const c = value / 255;
    return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function rgb(hex: string) {
  if (!/^#[a-f0-9]{6}$/i.test(hex)) throw new Error("Expected opaque RGB: " + hex);
  return [1, 3, 5].map((start) => parseInt(hex.slice(start, start + 2), 16));
}

function contrast(ink: string, overlay: string, base: string) {
  const rgba = overlay.match(/^rgba\(([\d., ]+)\)$/);
  const [r, g, b, alpha = 1] = rgba ? rgba[1].split(",").map(Number) : rgb(overlay);
  const background = rgb(base).map((c, i) => c * (1 - alpha) + [r, g, b][i] * alpha);
  const a = luminance(rgb(ink));
  const bLight = luminance(background);
  return (Math.max(a, bLight) + 0.05) / (Math.min(a, bLight) + 0.05);
}

it("checks every theme and highlight on prose, quotes, links, code and all installed syntax tokens", async () => {
  const css = await loadTheme();
  const { createRequire } = await vi.importActual<{
    createRequire(path: string): { resolve(id: string): string };
  }>("node:module");
  const { cwd } = await vi.importActual<{ cwd(): string }>("node:process");
  const { readFileSync } = await vi.importActual<{
    readFileSync(path: string, encoding: "utf8"): string;
  }>("node:fs");
  const github = readFileSync(createRequire(cwd() + "/package.json").resolve("highlight.js/styles/github.min.css"), "utf8");
  const tokens = new Set((github + css).match(/\.hljs-[\w-]+/g));
  expect(tokens.has(".hljs-comment")).toBe(true);
  expect(tokens.size).toBeGreaterThan(30);
  const colors = ["amber", "sage", "sky", "rose", "lavender", "active"];
  // Assert the CSS cascade contract too: token colors only apply outside
  // the painted range. Links inherit a separate foreground through nested spans.
  const selectors = colors.map((color) => "::highlight(kuu-hl-" + color + ")");
  expect(css).toContain(selectors.join(",\n") + " {\n  color: var(--highlight-ink, var(--ink));");
  expect(css).toMatch(/\.kuu-prose a\s*\{[^}]*--highlight-ink: var\(--prose-link\)/);
  expect(css).toMatch(/\.kuu-prose mark,\s*\.kuu-prose mark \*\s*\{\s*color: var\(--highlight-ink, var\(--ink\)\) !important/);
  expect(css).toMatch(/\.kuu-prose mark \*\s*\{\s*background-color: transparent !important/);
  expect(css).toMatch(/\.empty-state\s*\{[^}]*color: var\(--ink-secondary\)/);
  expect(css).toMatch(/\.kuu-prose pre\.kuu-code\s*\{[^}]*background: var\(--code-bg\)/);
  expect(css).toMatch(/\.kuu-prose code:not\(\.hljs\)\s*\{[^}]*background: var\(--code-bg\)/);
  expect(css).toMatch(/\.kuu-prose pre\.kuu-code code\.hljs\s*\{\s*background: transparent/);
  const themeValues = (name: string) => {
    const rule = css.split('[data-theme="' + name + '"] {')[1].split("}")[0];
    return Object.fromEntries(Array.from(rule.matchAll(/--([\w-]+): ([^;]+);/g), (m) => [m[1], m[2]]));
  };
  const warm = themeValues("warm");
  for (const theme of ["warm", "paper", "stone", "ink"]) {
    const v = { ...warm, ...themeValues(theme) };
    expect(contrast(v["ink-secondary"], v["bg-list"], v["bg-list"])).toBeGreaterThanOrEqual(4.5);
    const surfaces = new Map([
      ["text", v.bg], ["blockquote", v.bg], ["a", v.bg], ["th", v["surface-hover"]],
      ["inline code", v["code-bg"]], ["blockquote code", v["code-bg"]], ["pre", v["code-bg"]],
    ]);
    for (const token of tokens) {
      let base = v["code-bg"];
      if (token === ".hljs-addition" || token === ".hljs-deletion") {
        // GitHub diff tokens have their own background only in light themes.
        if (theme === "ink") {
          expect(css.split(token + " {")[1].split("}")[0]).toContain("background: transparent");
        } else {
          base = github.split(token + "{")[1].split("}")[0].split("background-color:")[1];
        }
      }
      surfaces.set(token, base);
    }
    for (const [index, color] of colors.entries()) {
      expect(css).toContain(selectors[index] + " {");
      const rule = css.split(selectors[index] + " {").at(-1)!.split("}")[0];
      expect(rule).toContain("background-color: var(--hl-" + color + ")");
      for (const [surface, base] of surfaces) {
        for (const foreground of ["ink", "prose-link"]) {
          const ratio = contrast(v[foreground], v["hl-" + color], base);
          expect(ratio, [theme, color, surface, foreground].join("/")).toBeGreaterThanOrEqual(4.5);
        }
      }
    }
  }
});

it.each([300, 316])("keeps fixed metadata and ellipsizes only the source at %ipx", async (width) => {
  const host = document.createElement("div");
  const { article } = await createWebMockPlatformAdapter().createClip({
    url: "https://example.org/narrow", title: "窄栏", contentMarkdown: "正文", siteName: "很长的来源".repeat(80),
  });
  const item = { ...article, isStarred: true, highlightCount: 1500, readingTimeMin: 1001,
    clippedAt: new Date(2021, 2, 4).getTime(), publishedAt: "2020-01-02" };
  host.innerHTML = renderToStaticMarkup(
    <ArticleList items={[item]} totalCount={1} hasMore={false} selectedId={null}
      loading={false} search="" onSearchChange={vi.fn()} onSelect={vi.fn()} onLoadMore={vi.fn()}
      embedded={width === 300} />
  );
  const style = document.createElement("style");
  style.textContent = await loadTheme();
  document.head.append(style);
  host.className = width === 300 ? "middle-column-stacked" : "";
  document.body.append(host);
  try {
    expect(getComputedStyle(width === 300 ? host : host.querySelector(".list-pane")!).width).toBe(width + "px");
    const meta = host.querySelector(".article-row-meta")!;
    const source = meta.querySelector(".article-source")!;
    expect(source.getAttribute("title")).toBe(article.siteName);
    expect(meta.textContent).toContain(width === 300 ? "2020-01-02" : "2021-03-04");
    expect(meta.textContent?.match(/999\+/g)).toHaveLength(2);
    expect(meta.querySelectorAll("svg")).toHaveLength(2);
    const rowStyle = getComputedStyle(meta);
    expect(rowStyle.minWidth).toMatch(/^0(px)?$/);
    expect(rowStyle.overflow).toBe("hidden");
    expect(rowStyle.whiteSpace).toBe("nowrap");
    for (const child of meta.children) {
      expect(getComputedStyle(child).flexShrink).toBe(child === source ? "1" : "0");
    }
    const sourceStyle = getComputedStyle(source);
    expect(sourceStyle.minWidth).toMatch(/^0(px)?$/);
    expect(sourceStyle.overflow).toBe("hidden");
    expect(sourceStyle.textOverflow).toBe("ellipsis");
  } finally {
    host.remove();
    style.remove();
  }
});
