import TurndownService from "turndown";
import {
  extractBestImageUrl,
  formatMarkdownImage,
  MAX_IMAGES_PER_ARTICLE,
  MAX_MARKDOWN_BYTES,
  resolveSafeHttpUrl,
  truncateUtf8Bytes,
  utf8ByteLength,
} from "./srcset.js";

export const MAX_TABLE_ROWS = 100;
export const MAX_TABLE_COLS = 20;
export const MAX_TABLE_CELLS = 2000;
export const MAX_TABLE_CELL_CHARS = 512;
export const MAX_TABLE_OUTPUT_BYTES = 128 * 1024;

export interface MarkdownConvertOptions {
  baseUrl?: string;
  maxImages?: number;
  /** RSS only. The parent assigns a fresh prefix per extraction. */
  slotPrefix?: string;
  rssFullText?: boolean;
  maxMarkdownBytes?: number;
}

export interface ImageSlot {
  slotId: number;
  alt: string;
  url: string;
  inline: boolean;
}

export interface MarkdownConvertResult {
  slots?: ImageSlot[];
  markdown: string;
  imageUrls: string[];
}

export function chooseCodeFence(code: string): string {
  let maxRun = 0;
  let current = 0;
  for (let i = 0; i < code.length; i++) {
    if (code[i] === "`") {
      current++;
      if (current > maxRun) maxRun = current;
    } else {
      current = 0;
    }
  }
  return "`".repeat(Math.max(3, maxRun + 1));
}

function isElementNode(node: Node | null | undefined): node is Element {
  return Boolean(node && node.nodeType === 1);
}

/**
 * Prevents "ghost images": Turndown converts children BEFORE parent rules run.
 * If an <img> sits inside a container whose parent rule replaces children via textContent
 * (<table>, <pre>, <code>, math containers) or removes the subtree (<script>, <style>, ...),
 * it MUST NOT be emitted or added to `imageUrls`.
 */
function isInsideDiscardedImageContainer(node: Node, keepTable: boolean): boolean {
  let cur: Node | null = node.parentNode;
  while (cur) {
    if (isElementNode(cur)) {
      const tag = cur.nodeName.toUpperCase();
      if (
        (tag === "TABLE" && !keepTable) ||
        tag === "PRE" ||
        tag === "CODE" ||
        tag === "MATH" ||
        tag === "SCRIPT" ||
        tag === "STYLE" ||
        tag === "NOSCRIPT" ||
        tag === "IFRAME" ||
        tag === "SVG"
      ) {
        return true;
      }
      if (
        cur.getAttribute("data-formula") ||
        cur.classList?.contains("katex") ||
        cur.classList?.contains("katex-display")
      ) {
        return true;
      }
    }
    cur = cur.parentNode;
  }
  return false;
}

function extractLatexFromMathElement(el: Element): { tex: string; isDisplay: boolean } | null {
  const tag = el.nodeName.toUpperCase();
  if (tag === "MATH") {
    const dataLatex = el.getAttribute("data-latex");
    const annotation = el.querySelector('annotation[encoding="application/x-tex"]');
    const tex = (dataLatex || annotation?.textContent || "").trim();
    if (!tex) return null;
    const displayAttr = (el.getAttribute("display") || "").toLowerCase();
    const isDisplay = displayAttr === "block" || el.getAttribute("data-display") === "true";
    return { tex, isDisplay };
  }

  const directFormula = el.getAttribute("data-formula") || el.getAttribute("data-latex");
  const annotation = el.querySelector('annotation[encoding="application/x-tex"]');
  const tex = (directFormula || annotation?.textContent || "").trim();
  if (!tex) return null;
  const isDisplay =
    el.classList?.contains("katex-display") ||
    tag === "DIV" ||
    el.getAttribute("data-display") === "true";
  return { tex, isDisplay };
}

function isMathElement(node: Node): node is Element {
  if (!isElementNode(node)) return false;
  const tag = node.nodeName.toUpperCase();
  return (
    tag === "MATH" ||
    Boolean(
      node.getAttribute("data-formula") ||
        node.getAttribute("data-latex") ||
        node.classList?.contains("katex") ||
        node.classList?.contains("katex-display")
    )
  );
}

function formatMathElement(el: Element): string {
  const extracted = extractLatexFromMathElement(el);
  if (!extracted) return el.textContent || "";
  return extracted.isDisplay ? `\n\n$$\n${extracted.tex}\n$$\n\n` : `$${extracted.tex}$`;
}

function extractCodeLang(codeEl: Element | null, preEl: Element): string {
  const candidates = [
    codeEl?.getAttribute("data-lang") || "",
    preEl.getAttribute("data-lang") || "",
    codeEl?.getAttribute("class") || "",
    preEl.getAttribute("class") || "",
  ];
  for (const raw of candidates) {
    if (!raw) continue;
    const dataLang = raw.trim();
    if (/^[a-zA-Z0-9_+#.-]+$/.test(dataLang) && !dataLang.includes(" ")) {
      if (raw === candidates[0] || raw === candidates[1]) {
        return dataLang;
      }
    }
    const langMatch = raw.match(/(?:language-|lang-)([a-zA-Z0-9_+#.-]+)/);
    if (langMatch) return langMatch[1];
  }
  return "";
}

function normalizeMarkdownWhitespace(raw: string): string {
  const lf = raw.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  const lines = lf.split("\n");
  const out: string[] = [];
  let inFenceChar: string | null = null;
  let inFenceLen = 0;
  let blankRun = 0;

  for (const line of lines) {
    const trimmedStart = line.trimStart();
    if (inFenceChar === null) {
      const openMatch = trimmedStart.match(/^(`{3,}|~{3,})/);
      if (openMatch) {
        inFenceChar = openMatch[1][0];
        inFenceLen = openMatch[1].length;
        blankRun = 0;
        out.push(line);
        continue;
      }
    } else {
      const closeRe = inFenceChar === "`" ? /^(`{3,})\s*$/ : /^(~{3,})\s*$/;
      const closeMatch = trimmedStart.match(closeRe);
      if (closeMatch && closeMatch[1].length >= inFenceLen) {
        inFenceChar = null;
        inFenceLen = 0;
        blankRun = 0;
        out.push(line);
        continue;
      }
    }

    if (inFenceChar !== null) {
      out.push(line);
    } else if (line.trim().length === 0) {
      blankRun++;
      if (blankRun <= 1 && out.length > 0) {
        out.push("");
      }
    } else {
      blankRun = 0;
      out.push(line.trimEnd());
    }
  }

  return out.join("\n").trim();
}

function generateCollisionFreePrefix(input: string | Node): string {
  const sourceText =
    typeof input === "string"
      ? input
      : ((input as Element).innerHTML ?? input.textContent ?? "");
  let attempt = 0;
  while (true) {
    const rand = Math.random().toString(36).slice(2, 10).toUpperCase();
    const prefix = `KUUIMGPH${attempt}${rand}X`;
    if (!sourceText.includes(prefix)) {
      return prefix;
    }
    attempt++;
  }
}

/**
 * Converts HTML string or DOM node to Markdown while collecting the exact normalized
 * image URLs emitted into the final (post-truncation) Markdown.
 *
 * Uses a collision-free per-call placeholder token during Turndown conversion and expands
 * placeholders in a single O(n) pass while enforcing `maxMarkdownBytes`, so image candidate
 * tracking is 100% immune to code blocks, quotes, alt text special characters, or truncation.
 */
export function htmlToMarkdownWithImages(
  input: string | Node,
  options: MarkdownConvertOptions = {}
): MarkdownConvertResult {
  const baseUrl = options.baseUrl;
  const maxImages = options.maxImages ?? MAX_IMAGES_PER_ARTICLE;
  const maxMarkdownBytes = Math.min(
    options.maxMarkdownBytes ?? MAX_MARKDOWN_BYTES,
    MAX_MARKDOWN_BYTES
  );

  const slotPrefix = options.rssFullText ? options.slotPrefix : undefined;
  const slots: ImageSlot[] = [];
  const placeholderPrefix = slotPrefix ?? generateCollisionFreePrefix(input);
  const tableImages = new WeakMap<Element, string>();
  const emittedImages: Array<{ url: string; alt: string; markdown: string }> = [];

  const service = new TurndownService({
    headingStyle: "atx",
    hr: "---",
    bulletListMarker: "-",
    codeBlockStyle: "fenced",
    emDelimiter: "*",
    strongDelimiter: "**",
    // Handle empty <math data-latex="..."> / <span data-formula="..."> AND preserve non-empty
    // converted child content (e.g. `<p><math data-latex="x"></math></p>`) BEFORE Turndown's
    // built-in blank rule drops elements whose original textContent was empty (P2-4, P2-5).
    blankReplacement: (content, node) => {
      if (isMathElement(node as unknown as Node)) {
        return formatMathElement(node as unknown as Element);
      }
      const isBlock = (node as unknown as { isBlock?: boolean }).isBlock;
      if (content && content.trim().length > 0) {
        return isBlock ? `\n\n${content}\n\n` : content;
      }
      return isBlock ? "\n\n" : "";
    },
  });

  // 1. Fenced code blocks with dynamic fence length & language hint
  service.addRule("fencedCodeBlockWithDynamicFence", {
    filter: (node) => node.nodeName === "PRE",
    replacement: (_content, node) => {
      const preEl = node as Element;
      const codeEl = preEl.querySelector("code");
      const lang = extractCodeLang(codeEl, preEl);
      const rawCode = ((codeEl ?? preEl).textContent || "")
        .replace(/\r\n/g, "\n")
        .replace(/\r/g, "\n")
        .replace(/\n$/, "");
      const fence = chooseCodeFence(rawCode);
      return `\n\n${fence}${lang}\n${rawCode}\n${fence}\n\n`;
    },
  });

  // 2. Unified image rule (registered BEFORE texFormula so texFormula has higher priority in Turndown's
  // LIFO rule stack, AND explicitly excludes formula <img> elements with data-formula/data-latex) (P2-5).
  service.addRule("kuuSafeImage", {
    filter: (node) =>
      node.nodeName === "IMG" &&
      !((node as Element).getAttribute("data-formula") || (node as Element).getAttribute("data-latex")),
    replacement: (_content, node) => {
      if (!isElementNode(node)) return "";
      const cell = options.rssFullText ? node.closest("td, th") : null;
      if (isInsideDiscardedImageContainer(node, !!cell)) return "";

      const resolved =
        extractBestImageUrl(node, baseUrl) ||
        resolveSafeHttpUrl(node.getAttribute("src"), baseUrl);
      if (!resolved) return "";

      const host = new URL(resolved).hostname.replace(/\.+$/, "");
      if (
        (host === "invalid" || host.endsWith(".invalid")) &&
        !(options.rssFullText && /^https:\/\/kuu-inline\.invalid\/[0-9a-f]{32}\/\d{38}$/.test(resolved))
      ) {
        return "";
      }
      const alt = node.getAttribute("alt") || "";
      const idx = emittedImages.length;
      emittedImages.push({
        url: resolved,
        alt,
        markdown: slotPrefix ? "" : formatMarkdownImage(alt, resolved),
      });
      const token = `${placeholderPrefix}${idx}Z`;
      // Table conversion rebuilds cells from textContent. Carry only real
      // child tokens into retained cells, never rescan the Markdown as HTML.
      if (cell) {
        const previous = tableImages.get(cell) ?? "";
        if (previous.length + token.length <= MAX_TABLE_CELL_CHARS) {
          tableImages.set(cell, previous + token);
        }
      }
      return token;
    },
  });

  // 3. TeX math: supports Defuddle standardized <math data-latex="..."> + KaTeX + Zhihu data-formula
  // Registered AFTER kuuSafeImage so it wins priority on <img data-formula="...">!
  service.addRule("texFormula", {
    filter: (node) => isMathElement(node),
    replacement: (_content, node) => formatMathElement(node as Element),
  });

  // 4. Bounded GFM tables (prevents adversarial sparse-matrix OOM)
  service.addRule("boundedGfmTable", {
    filter: "table",
    replacement: (_content, node) => {
      const table = node as Element;
      const rawRows = Array.from(table.querySelectorAll("tr"));
      if (rawRows.length === 0) return "";

      // Skip nested sub-tables by filtering rows whose closest table is this table
      const ownRows = rawRows.filter((tr) => {
        let p: Node | null = tr.parentNode;
        while (p && p !== table) {
          if (isElementNode(p) && p.nodeName.toUpperCase() === "TABLE") {
            return false;
          }
          p = p.parentNode;
        }
        return p === table;
      });

      const cappedRows = ownRows.slice(0, MAX_TABLE_ROWS);
      if (cappedRows.length === 0) return "";

      const matrix: string[][] = [];
      let totalCells = 0;
      let colCount = 0;

      const columnLimit = options.rssFullText ? 64 : MAX_TABLE_COLS;
      for (const tr of cappedRows) {
        if (totalCells >= MAX_TABLE_CELLS) break;
        const cells = Array.from(tr.children).filter((child) => {
          const t = child.nodeName.toUpperCase();
          return t === "TH" || t === "TD";
        });
        const rowCells: string[] = [];
        for (const cell of cells.slice(0, columnLimit)) {
          if (totalCells >= MAX_TABLE_CELLS) break;
          const text = (cell.textContent || "")
            .replace(/\s+/g, " ")
            .replace(/\|/g, "\\|")
            .trim()
            .slice(0, MAX_TABLE_CELL_CHARS);
          const tokens = tableImages.get(cell) ?? "";
          rowCells.push(text.slice(0, MAX_TABLE_CELL_CHARS - tokens.length) + tokens);
          totalCells++;
        }
        if (rowCells.length > 0) {
          if (rowCells.length > colCount) {
            colCount = Math.min(rowCells.length, columnLimit);
          }
          matrix.push(rowCells);
        }
      }

      if (matrix.length === 0 || colCount === 0) return "";

      const formatRow = (row: string[]): string => {
        const padded: string[] = [];
        for (let i = 0; i < colCount; i++) {
          padded.push(row[i] ?? "");
        }
        return `| ${padded.join(" | ")} |`;
      };

      const lines: string[] = [];
      let bytesUsed = 0;
      const pushLine = (line: string): boolean => {
        const lineBytes = utf8ByteLength(line) + 1;
        if (bytesUsed + lineBytes > MAX_TABLE_OUTPUT_BYTES) return false;
        lines.push(line);
        bytesUsed += lineBytes;
        return true;
      };

      if (!pushLine(formatRow(matrix[0]))) return "";
      if (!pushLine(`| ${Array(colCount).fill("---").join(" | ")} |`)) return "";
      for (let i = 1; i < matrix.length; i++) {
        if (!pushLine(formatRow(matrix[i]))) break;
      }

      return `\n\n${lines.join("\n")}\n\n`;
    },
  });

  service.remove(["script", "style", "noscript", "iframe"]);

  const rawMarkdown = service.turndown(input as TurndownService.Node | string);
  const normalized = normalizeMarkdownWhitespace(rawMarkdown);

  // Single O(n) pass: expand exact converter-emitted image placeholders while enforcing
  // `maxMarkdownBytes`, recording `imageUrls` strictly for images that fit intact.
  const seenImages = new Set<string>();
  const finalImageUrls: string[] = [];
  let inlineCount = 0;
  const chunks: string[] = [];
  let bytesUsed = 0;
  let pos = 0;
  const totalLen = normalized.length;

  while (pos < totalLen && bytesUsed < maxMarkdownBytes) {
    const nextIdx =
      emittedImages.length > 0 ? normalized.indexOf(placeholderPrefix, pos) : -1;
    const textEnd = nextIdx === -1 ? totalLen : nextIdx;

    if (textEnd > pos) {
      const segment = normalized.slice(pos, textEnd);
      const segBytes = utf8ByteLength(segment);
      const remaining = maxMarkdownBytes - bytesUsed;
      if (segBytes <= remaining) {
        chunks.push(segment);
        bytesUsed += segBytes;
      } else {
        chunks.push(truncateUtf8Bytes(segment, remaining));
        bytesUsed = maxMarkdownBytes;
        break;
      }
    }

    if (nextIdx === -1) break;

    const numStart = nextIdx + placeholderPrefix.length;
    let numEnd = numStart;
    while (numEnd < totalLen && normalized[numEnd] >= "0" && normalized[numEnd] <= "9") {
      numEnd++;
    }
    if (numEnd > numStart && numEnd < totalLen && normalized[numEnd] === "Z") {
      const imgIdx = Number(normalized.slice(numStart, numEnd));
      const entry = emittedImages[imgIdx];
      if (entry) {
        // Only markers surviving Turndown and table clipping get a slot.
        // Keep markers opaque through IPC. Rust expands once.
        if (slotPrefix) {
          const slotId = slots.length;
          const marker = slotPrefix + slotId + "Z";
          if (bytesUsed + marker.length > maxMarkdownBytes) break;
          slots.push({
            slotId,
            url: entry.url,
            alt: entry.alt,
            inline: entry.url.startsWith("https://kuu-inline.invalid/"),
          });
          chunks.push(marker);
          bytesUsed += marker.length;
          pos = numEnd + 1;
          continue;
        }
        const imgBytes = utf8ByteLength(entry.markdown);
        if (bytesUsed + imgBytes <= maxMarkdownBytes) {
          chunks.push(entry.markdown);
          bytesUsed += imgBytes;
          const inline = options.rssFullText && entry.url.startsWith("https://kuu-inline.invalid/");
          // Rust applies the combined cap after failed/deduplicated inline images are known.
          if (
            !seenImages.has(entry.url) &&
            (inline ? inlineCount < 64 : finalImageUrls.length - inlineCount < maxImages)
          ) {
            if (inline) inlineCount++;
            seenImages.add(entry.url);
            finalImageUrls.push(entry.url);
          }
          pos = numEnd + 1;
          continue;
        }
        // Image does not fit intact within remaining byte budget -> stop cleanly (zero ghost URLs)
        break;
      }
    }

    // Fallback: emit literal prefix char and advance monotonically
    const ch = normalized[nextIdx];
    const chBytes = utf8ByteLength(ch);
    if (bytesUsed + chBytes > maxMarkdownBytes) break;
    chunks.push(ch);
    bytesUsed += chBytes;
    pos = nextIdx + 1;
  }

  return {
    markdown: chunks.join("").trim(),
    imageUrls: finalImageUrls,
    ...(slotPrefix ? { slots } : {}),
  };
}

export function htmlToMarkdown(html: string, baseUrl?: string): string {
  return htmlToMarkdownWithImages(html, { baseUrl }).markdown;
}
