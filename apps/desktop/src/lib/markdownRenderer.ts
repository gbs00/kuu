import { isInternalSource } from "./articleDisplay";
import DOMPurify from "dompurify";
import hljs from "highlight.js/lib/core";
import bash from "highlight.js/lib/languages/bash";
import css from "highlight.js/lib/languages/css";
import go from "highlight.js/lib/languages/go";
import javascript from "highlight.js/lib/languages/javascript";
import json from "highlight.js/lib/languages/json";
import markdown from "highlight.js/lib/languages/markdown";
import python from "highlight.js/lib/languages/python";
import rust from "highlight.js/lib/languages/rust";
import sql from "highlight.js/lib/languages/sql";
import typescript from "highlight.js/lib/languages/typescript";
import xml from "highlight.js/lib/languages/xml";
import yaml from "highlight.js/lib/languages/yaml";
import katex from "katex";
import MarkdownIt from "markdown-it";
import type { MediaAssetRef } from "@kuu/shared";

hljs.registerLanguage("bash", bash);
hljs.registerLanguage("sh", bash);
hljs.registerLanguage("css", css);
hljs.registerLanguage("go", go);
hljs.registerLanguage("javascript", javascript);
hljs.registerLanguage("js", javascript);
hljs.registerLanguage("json", json);
hljs.registerLanguage("markdown", markdown);
hljs.registerLanguage("md", markdown);
hljs.registerLanguage("python", python);
hljs.registerLanguage("py", python);
hljs.registerLanguage("rust", rust);
hljs.registerLanguage("rs", rust);
hljs.registerLanguage("sql", sql);
hljs.registerLanguage("typescript", typescript);
hljs.registerLanguage("ts", typescript);
hljs.registerLanguage("html", xml);
hljs.registerLanguage("xml", xml);
hljs.registerLanguage("yaml", yaml);
hljs.registerLanguage("yml", yaml);

export interface TocHeading {
  id: string;
  text: string;
  level: number;
  paragraphIndex: number;
}

export interface RenderedArticle {
  html: string;
  toc: TocHeading[];
  paragraphCount: number;
}

const md: MarkdownIt = new MarkdownIt({
  html: false,
  linkify: true,
  typographer: true,
  highlight(str: string, lang: string): string {
    if (lang && hljs.getLanguage(lang)) {
      try {
        return `<pre class="kuu-code"><code class="hljs language-${lang}">${
          hljs.highlight(str, { language: lang, ignoreIllegals: true }).value
        }</code></pre>`;
      } catch {
        // Fallback to escaped plain code block
      }
    }
    return `<pre class="kuu-code"><code class="hljs">${md.utils.escapeHtml(str)}</code></pre>`;
  },
});

/**
 * O(n) single-pass cursor for CommonMark blockquote prefixes (`> > ...`), completely avoiding
 * regex catastrophic backtracking on deeply nested quoted lines (P1-2).
 */
function parseBlockquotePrefix(line: string): { depth: number; rest: string } {
  let pos = 0;
  let depth = 0;
  const len = line.length;

  while (pos < len) {
    let spaces = 0;
    while (pos + spaces < len && line[pos + spaces] === " " && spaces < 3) {
      spaces++;
    }
    if (pos + spaces < len && line[pos + spaces] === ">") {
      depth++;
      pos += spaces + 1;
      if (pos < len && line[pos] === " ") {
        pos++;
      }
    } else {
      break;
    }
  }

  return { depth, rest: line.slice(pos) };
}

function parseFenceMarker(rest: string): { char: "`" | "~"; len: number; info: string } | null {
  let pos = 0;
  const len = rest.length;
  let spaces = 0;
  while (pos < len && rest[pos] === " " && spaces < 3) {
    pos++;
    spaces++;
  }
  if (pos >= len) return null;
  const ch = rest[pos];
  if (ch !== "`" && ch !== "~") return null;

  let end = pos;
  while (end < len && rest[end] === ch) end++;
  const runLen = end - pos;
  if (runLen < 3) return null;

  const info = rest.slice(end);
  return { char: ch, len: runLen, info };
}

function protectFencedCodeBlocks(markdownText: string, codeSegments: string[]): string {
  const lines = markdownText.replace(/\r\n/g, "\n").replace(/\r/g, "\n").split("\n");
  const out: string[] = [];
  let inFenceChar: "`" | "~" | null = null;
  let inFenceLen = 0;
  let inBlockquoteDepth = 0;
  let fenceLines: string[] = [];

  for (const line of lines) {
    const { depth: lineQuoteDepth, rest } = parseBlockquotePrefix(line);

    if (inFenceChar === null) {
      const marker = parseFenceMarker(rest);
      // CommonMark: backtick fence info string cannot contain backticks
      if (marker && !(marker.char === "`" && marker.info.includes("`"))) {
        inFenceChar = marker.char;
        inFenceLen = marker.len;
        inBlockquoteDepth = lineQuoteDepth;
        fenceLines = [line];
        continue;
      }
      out.push(line);
    } else {
      // Leaving a blockquote ends any fenced code block opened inside that blockquote
      if (inBlockquoteDepth > 0 && lineQuoteDepth < inBlockquoteDepth) {
        const idx = codeSegments.push(fenceLines.join("\n")) - 1;
        out.push(`@@KUU_CODE_${idx}@@`);
        inFenceChar = null;
        inFenceLen = 0;
        inBlockquoteDepth = 0;
        fenceLines = [];
        out.push(line);
        continue;
      }

      fenceLines.push(line);
      if (lineQuoteDepth === inBlockquoteDepth) {
        const marker = parseFenceMarker(rest);
        if (
          marker &&
          marker.char === inFenceChar &&
          marker.len >= inFenceLen &&
          marker.info.trim().length === 0
        ) {
          const idx = codeSegments.push(fenceLines.join("\n")) - 1;
          out.push(`@@KUU_CODE_${idx}@@`);
          inFenceChar = null;
          inFenceLen = 0;
          inBlockquoteDepth = 0;
          fenceLines = [];
        }
      }
    }
  }

  // Unclosed fence runs to EOF per CommonMark and must still remain protected from KaTeX
  if (inFenceChar !== null && fenceLines.length > 0) {
    const idx = codeSegments.push(fenceLines.join("\n")) - 1;
    out.push(`@@KUU_CODE_${idx}@@`);
  }

  return out.join("\n");
}

/**
 * Strictly O(n) two-pass CommonMark single-line inline backtick span scanner (P1-2, P2-6).
 * Pass 1 indexes every backtick run by its exact length; Pass 2 advances per-length cursors
 * monotonically so even thousands of unmatched backtick runs of varying lengths complete in O(n).
 */
function protectInlineCodeSpans(text: string, codeSegments: string[]): string {
  const lines = text.split("\n");
  const outLines = lines.map((line) => {
    if (!line.includes("`")) return line;

    const runs: Array<{ start: number; end: number; len: number }> = [];
    const byLen = new Map<number, number[]>();
    const n = line.length;

    // Pass 1: collect all backtick runs and bucket run indices by exact run length
    let i = 0;
    while (i < n) {
      if (line[i] === "`") {
        const start = i;
        while (i < n && line[i] === "`") i++;
        const runLen = i - start;
        const runIdx = runs.length;
        runs.push({ start, end: i, len: runLen });
        let bucket = byLen.get(runLen);
        if (!bucket) {
          bucket = [];
          byLen.set(runLen, bucket);
        }
        bucket.push(runIdx);
      } else {
        i++;
      }
    }

    if (runs.length < 2) return line;

    // Pass 2: monotonic per-length cursors guarantee total O(n) work
    const cursorByLen = new Map<number, number>();
    let out = "";
    let textPos = 0;
    let rIdx = 0;

    while (rIdx < runs.length) {
      const openRun = runs[rIdx];
      const bucket = byLen.get(openRun.len)!;
      let cursor = cursorByLen.get(openRun.len) ?? 0;
      while (cursor < bucket.length && bucket[cursor] <= rIdx) {
        cursor++;
      }
      cursorByLen.set(openRun.len, cursor);

      if (cursor < bucket.length) {
        const closeRunIdx = bucket[cursor];
        const closeRun = runs[closeRunIdx];
        cursorByLen.set(openRun.len, cursor + 1);

        out += line.slice(textPos, openRun.start);
        const span = line.slice(openRun.start, closeRun.end);
        const segIdx = codeSegments.push(span) - 1;
        out += `@@KUU_CODE_${segIdx}@@`;
        textPos = closeRun.end;
        rIdx = closeRunIdx + 1;
      } else {
        // No closing run of this length exists ahead; leave literal backticks untouched
        rIdx++;
      }
    }

    out += line.slice(textPos);
    return out;
  });
  return outLines.join("\n");
}

function renderMathExpressions(markdownText: string): {
  processed: string;
  mathPlaceholders: Map<string, string>;
} {
  const placeholders = new Map<string, string>();
  const codeSegments: string[] = [];

  let protectedText = protectFencedCodeBlocks(markdownText, codeSegments);
  protectedText = protectInlineCodeSpans(protectedText, codeSegments);

  protectedText = protectedText.replace(/\$\$([\s\S]+?)\$\$/g, (_match, expr: string) => {
    const token = `@@KUU_MATH_BLOCK_${placeholders.size}@@`;
    try {
      const html = `<div class="kuu-math-block">${katex.renderToString(expr.trim(), {
        displayMode: true,
        throwOnError: false,
        strict: false,
      })}</div>`;
      placeholders.set(token, html);
      return `\n\n${token}\n\n`;
    } catch {
      return _match;
    }
  });

  protectedText = protectedText.replace(
    /(?<!\\)\$([^\s$][^$\n]*?[^\s$]|[^\s$])\$/g,
    (_match, expr: string) => {
      if (/^\d+([.,]\d+)?$/.test(expr.trim())) {
        return _match;
      }
      const token = `@@KUU_MATH_INLINE_${placeholders.size}@@`;
      try {
        const html = katex.renderToString(expr.trim(), {
          displayMode: false,
          throwOnError: false,
          strict: false,
        });
        placeholders.set(token, html);
        return token;
      } catch {
        return _match;
      }
    }
  );

  protectedText = protectedText.replace(/@@KUU_CODE_(\d+)@@/g, (_m, i) => codeSegments[Number(i)]);

  return { processed: protectedText, mathPlaceholders: placeholders };
}

const STRICT_KUU_MEDIA_RE = /^kuu-media:\/\/localhost\/(?:preview|original)\/[0-9a-f]{64}$/;

export function isSafeKuuMediaUrl(url: string): boolean {
  return STRICT_KUU_MEDIA_RE.test(url);
}

function lookupMediaAsset(
  mediaMap: Record<string, MediaAssetRef>,
  rawSrc: string
): MediaAssetRef | undefined {
  if (!rawSrc) return undefined;
  const direct = mediaMap[rawSrc];
  if (direct) return direct;

  const candidates = new Set<string>();
  const addVariant = (v: string) => {
    if (v && v !== rawSrc) candidates.add(v);
  };

  try {
    const decoded = decodeURI(rawSrc);
    addVariant(decoded);
    addVariant(decoded.replace(/%28/gi, "(").replace(/%29/gi, ")"));
    addVariant(decoded.replace(/\(/g, "%28").replace(/\)/g, "%29"));
  } catch {
    // Ignore malformed percent sequences
  }

  try {
    const encoded = encodeURI(rawSrc);
    addVariant(encoded);
    addVariant(encoded.replace(/\(/g, "%28").replace(/\)/g, "%29"));
  } catch {
    // Ignore encodeURI failures
  }

  addVariant(rawSrc.replace(/%28/gi, "(").replace(/%29/gi, ")"));
  addVariant(rawSrc.replace(/\(/g, "%28").replace(/\)/g, "%29"));

  for (const key of candidates) {
    if (mediaMap[key]) return mediaMap[key];
  }
  return undefined;
}

export function renderArticleMarkdown(
  markdownSource: string,
  mediaMap: Record<string, MediaAssetRef>,
  articleTitle?: string,
  keepDuplicateTitle = false
): RenderedArticle {
  const { processed, mathPlaceholders } = renderMathExpressions(markdownSource);
  let rawHtml = md.render(processed);

  // Single-pass replacement instead of O(N*M) split/join loop
  if (mathPlaceholders.size > 0) {
    rawHtml = rawHtml.replace(
      /@@KUU_MATH_(?:BLOCK|INLINE)_\d+@@/g,
      (token) => mathPlaceholders.get(token) ?? token
    );
  }

  const cleanHtml = DOMPurify.sanitize(rawHtml, {
    USE_PROFILES: { html: true, mathMl: true, svg: true },
    ALLOWED_URI_REGEXP:
      /^(?:(?:https?|mailto|kuu-media):|[^a-z]|[a-z+.-]+(?:[^a-z+.-:]|$))/i,
    ADD_ATTR: ["target", "rel", "loading", "decoding", "data-original-src", "data-p-idx"],
  });

  const parser = new DOMParser();
  const doc = parser.parseFromString(`<div id="kuu-root">${cleanHtml}</div>`, "text/html");
  const root = doc.getElementById("kuu-root");
  if (!root) {
    return { html: cleanHtml, toc: [], paragraphCount: 0 };
  }

  // Enforce strict local-media boundary: ONLY kuu-media:// images are rendered as <img>.
  // Uncached or skipped remote images become inert placeholders so WKWebView NEVER bypasses Rust SSRF/5MiB/EXIF guards.
  root.querySelectorAll("img").forEach((img) => {
    const rawSrc = img.getAttribute("src") || "";
    const asset = lookupMediaAsset(mediaMap, rawSrc);
    if (asset && isSafeKuuMediaUrl(asset.previewUrl)) {
      img.setAttribute("src", asset.previewUrl);
      if (isSafeKuuMediaUrl(asset.originalLocalUrl)) {
        img.setAttribute("data-original-src", asset.originalLocalUrl);
      } else {
        img.removeAttribute("data-original-src");
      }
      if (asset.width > 0 && asset.height > 0) {
        img.setAttribute("width", String(asset.width));
        img.setAttribute("height", String(asset.height));
        img.style.aspectRatio = `${asset.width} / ${asset.height}`;
      }
      img.setAttribute("loading", "lazy");
      img.setAttribute("decoding", "async");
      img.classList.add("kuu-img");
    } else {
      const altText = (img.getAttribute("alt") || "").trim();
      const label = altText
        ? `图片未本地缓存（${altText}）`
        : "图片缓存中或已按本地安全策略跳过";
      const placeholder = doc.createElement("span");
      placeholder.className = "kuu-img-placeholder";
      placeholder.setAttribute("data-placeholder-label", label);
      placeholder.setAttribute("aria-label", label);
      placeholder.setAttribute("role", "img");
      img.replaceWith(placeholder);
    }
  });

  root.querySelectorAll("a[href]").forEach((a) => {
    const href = a.getAttribute("href") || "";
    // Drop internal destinations before WKWebView can offer context-menu
    // navigation or open them via a modified click. Keep the visible label.
    try {
      if (isInternalSource(new URL(href, "https://reader.invalid/"))) {
        a.removeAttribute("href");
        return;
      }
    } catch {
      a.removeAttribute("href");
      return;
    }
    if (href.startsWith("http://") || href.startsWith("https://")) {
      a.setAttribute("target", "_blank");
      a.setAttribute("rel", "noopener noreferrer");
    }
  });

  const toc: TocHeading[] = [];
  let pIdx = 0;

  const blockSelector = "h1, h2, h3, h4, p, blockquote, li, pre, table";
  root.querySelectorAll(blockSelector).forEach((el) => {
    if (el.parentElement && el.parentElement.closest("blockquote, li")) {
      return;
    }
    const idx = pIdx++;
    el.setAttribute("data-p-idx", String(idx));

    const tag = el.tagName.toLowerCase();
    const normText = (el.textContent || "").trim();
    if (
      !keepDuplicateTitle &&
      idx === 0 &&
      tag === "h1" &&
      articleTitle &&
      normText.toLowerCase() === articleTitle.trim().toLowerCase()
    ) {
      el.classList.add("kuu-dup-h1");
      return;
    }

    if (tag === "h1" || tag === "h2" || tag === "h3") {
      if (normText) {
        const headingId = `kuu-h-${idx}`;
        el.setAttribute("id", headingId);
        toc.push({
          id: headingId,
          text: normText,
          level: Number(tag[1]),
          paragraphIndex: idx,
        });
      }
    }
  });

  return {
    html: root.innerHTML,
    toc,
    paragraphCount: pIdx,
  };
}
