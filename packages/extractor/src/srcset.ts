export const MAX_URL_BYTES = 2048;
export const MAX_MARKDOWN_BYTES = 2 * 1024 * 1024;
export const MAX_RSS_IMAGES_PER_ARTICLE = 30;
export const MAX_CLIP_IMAGES_PER_ARTICLE = 60;
export const MAX_IMAGES_PER_ARTICLE = MAX_RSS_IMAGES_PER_ARTICLE;
export const TARGET_IMAGE_WIDTH = 1600;
export const MAX_IMAGE_DENSITY = 3.0;

export const LAZY_IMAGE_ATTRS = [
  "data-actualsrc",
  "data-original",
  "data-src",
  "data-lazy-src",
  "data-url",
  "data-echo",
] as const;

export const LAZY_SRCSET_ATTRS = ["data-srcset", "data-lazy-srcset", "srcset"] as const;

const utf8Encoder = new TextEncoder();

export function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text).byteLength;
}

export function truncateUtf8Bytes(text: string, maxBytes: number): string {
  if (maxBytes <= 0 || text.length === 0) return "";
  if (utf8ByteLength(text) <= maxBytes) return text;

  let bytes = 0;
  let endIndex = 0;
  for (let i = 0; i < text.length; ) {
    const codePoint = text.codePointAt(i)!;
    const charLen = codePoint > 0xffff ? 2 : 1;
    const utf8Len =
      codePoint <= 0x7f ? 1 : codePoint <= 0x7ff ? 2 : codePoint <= 0xffff ? 3 : 4;
    if (bytes + utf8Len > maxBytes) {
      break;
    }
    bytes += utf8Len;
    i += charLen;
    endIndex = i;
  }
  return text.slice(0, endIndex);
}

export function isPlaceholderSrc(src: string | null | undefined): boolean {
  if (!src) return true;
  const trimmed = src.trim();
  if (!trimmed) return true;
  const lower = trimmed.toLowerCase();
  if (lower.startsWith("data:image/")) return true;
  if (lower.startsWith("blob:") || lower.startsWith("javascript:")) return true;
  if (lower.includes("spacer.gif") || lower.includes("blank.gif")) return true;
  return false;
}

export function resolveSafeHttpUrl(raw: string | null | undefined, baseUrl?: string): string | null {
  if (!raw) return null;
  let trimmed = raw.trim();
  if (!trimmed) return null;
  if (/[\x00-\x1f\x7f]/.test(trimmed)) return null;

  // Protocol-relative URL
  if (trimmed.startsWith("//")) {
    trimmed = `https:${trimmed}`;
  }

  let parsed: URL;
  try {
    parsed = baseUrl ? new URL(trimmed, baseUrl) : new URL(trimmed);
  } catch {
    return null;
  }

  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    return null;
  }
  if (parsed.username || parsed.password) {
    return null;
  }

  // Upgrade legacy WeChat HTTP image URLs to HTTPS
  if (parsed.protocol === "http:" && parsed.hostname.toLowerCase() === "mmbiz.qpic.cn") {
    parsed.protocol = "https:";
  }

  const normalized = parsed.toString();
  if (utf8ByteLength(normalized) > MAX_URL_BYTES) {
    return null;
  }
  return normalized;
}

export function resolveDocumentBaseUrl(doc: Document, pageUrl: string): string {
  const baseEl = doc.querySelector("base[href]");
  const rawBase = baseEl?.getAttribute("href");
  if (rawBase) {
    const resolved = resolveSafeHttpUrl(rawBase, pageUrl);
    if (resolved) {
      return resolved;
    }
  }
  return pageUrl;
}

function isTrackingPixelUrl(url: string): boolean {
  const lower = url.toLowerCase();
  return (
    lower.includes("pixel.") ||
    lower.includes("/pixel?") ||
    lower.includes("beacon.") ||
    lower.includes("spacer.gif") ||
    lower.includes("blank.gif")
  );
}

/**
 * Checks whether an `<img>` element is a tiny/hidden tracking pixel based on layout
 * dimensions and inline visibility — intentionally NOT rejecting an element solely because
 * its placeholder `src` is `blank.gif`/`spacer.gif` when valid lazy attributes exist (P2-4).
 */
export function isTrackingPixelElement(el: Element): boolean {
  const parseDim = (attr: string): number | null => {
    const raw = el.getAttribute(attr);
    if (!raw) return null;
    const cleaned = raw.trim().replace(/px$/i, "");
    const n = Number(cleaned);
    return Number.isFinite(n) && n >= 0 ? n : null;
  };

  const w = parseDim("width");
  const h = parseDim("height");
  if ((w !== null && w <= 2) || (h !== null && h <= 2)) {
    return true;
  }

  const style = (el.getAttribute("style") || "").toLowerCase();
  if (
    style.includes("display:none") ||
    style.includes("display: none") ||
    style.includes("visibility:hidden") ||
    style.includes("visibility: hidden")
  ) {
    return true;
  }

  return false;
}

export function isTrackingPixel(el: Element): boolean {
  if (isTrackingPixelElement(el)) return true;
  // Only check src URL tracking pattern when no lazy attributes provide a real replacement
  for (const attr of LAZY_IMAGE_ATTRS) {
    const val = el.getAttribute(attr);
    if (val && !isPlaceholderSrc(val)) {
      return false;
    }
  }
  const src = el.getAttribute("src") || "";
  return isTrackingPixelUrl(src);
}

type SrcsetDescriptor =
  | { kind: "width"; value: number }
  | { kind: "density"; value: number };

function isAsciiWhitespace(ch: string): boolean {
  return ch === " " || ch === "\t" || ch === "\n" || ch === "\r" || ch === "\f";
}

function parseWhatwgPositiveFloat(raw: string): number | null {
  if (!raw) return null;
  if (!/^(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?$/.test(raw)) {
    return null;
  }
  const n = Number(raw);
  if (!Number.isFinite(n) || n <= 0) return null;
  return n;
}

function parseSrcsetDescriptor(desc: string | null): SrcsetDescriptor | null {
  if (desc === null) {
    return { kind: "density", value: 1.0 };
  }
  const tokens = desc.trim().split(/[\t\n\f\r ]+/).filter(Boolean);
  if (tokens.length === 0) {
    return { kind: "density", value: 1.0 };
  }
  if (tokens.length > 1) {
    return null;
  }
  const tok = tokens[0];
  if (tok.endsWith("w")) {
    const numStr = tok.slice(0, -1);
    if (!/^\d+$/.test(numStr)) return null;
    const width = Number(numStr);
    if (!Number.isSafeInteger(width) || width <= 0) return null;
    return { kind: "width", value: width };
  }
  if (tok.endsWith("x")) {
    const density = parseWhatwgPositiveFloat(tok.slice(0, -1));
    if (density === null) return null;
    return { kind: "density", value: density };
  }
  return null;
}

/**
 * WHATWG HTML spec compliant srcset parser.
 * Properly handles URLs containing commas (e.g. Substack / Cloudinary CDN transforms).
 */
export function parseSrcsetCandidates(
  raw: string
): Array<{ url: string; descriptor: string | null }> {
  const candidates: Array<{ url: string; descriptor: string | null }> = [];
  const len = raw.length;
  let pos = 0;

  while (pos < len) {
    while (pos < len && (isAsciiWhitespace(raw[pos]) || raw[pos] === ",")) {
      pos++;
    }
    if (pos >= len) break;

    const urlStart = pos;
    while (pos < len && !isAsciiWhitespace(raw[pos])) {
      pos++;
    }
    let url = raw.slice(urlStart, pos);

    if (url.endsWith(",")) {
      url = url.replace(/,+$/, "");
      if (url) {
        candidates.push({ url, descriptor: null });
      }
      continue;
    }

    while (pos < len && isAsciiWhitespace(raw[pos])) {
      pos++;
    }

    const descStart = pos;
    let inParens = false;
    while (pos < len) {
      const ch = raw[pos];
      if (ch === "(") {
        inParens = true;
      } else if (ch === ")") {
        inParens = false;
      } else if (ch === "," && !inParens) {
        break;
      }
      pos++;
    }
    const desc = raw.slice(descStart, pos).trim();
    if (pos < len && raw[pos] === ",") {
      pos++;
    }
    if (url) {
      candidates.push({ url, descriptor: desc.length > 0 ? desc : null });
    }
  }

  return candidates;
}

/**
 * Picks the best safe HTTP(S) candidate from a `srcset` attribute,
 * matching Kuu's Rust target strategy (prefer <= 1600w highest, else smallest > 1600w;
 * or <= 3.0x highest density, else smallest > 3.0x).
 */
export function pickBestSrcsetCandidate(srcset: string, baseUrl?: string): string | null {
  const parsedCandidates = parseSrcsetCandidates(srcset);
  let inline: string | null = null;
  const widthEntries: Array<{ w: number; url: string }> = [];
  const densityEntries: Array<{ d: number; url: string }> = [];

  for (const item of parsedCandidates) {
    const desc = parseSrcsetDescriptor(item.descriptor);
    if (!desc) continue;
    const resolved = resolveSafeHttpUrl(item.url, baseUrl);
    if (!resolved) continue;
    if (resolved.startsWith("https://kuu-inline.invalid/")) {
      inline ??= resolved;
      continue;
    }
    if (desc.kind === "width") {
      widthEntries.push({ w: desc.value, url: resolved });
    } else {
      densityEntries.push({ d: desc.value, url: resolved });
    }
  }

  if (widthEntries.length > 0) {
    const leTarget = widthEntries.filter((e) => e.w <= TARGET_IMAGE_WIDTH);
    if (leTarget.length > 0) {
      leTarget.sort((a, b) => b.w - a.w);
      return leTarget[0].url;
    }
    widthEntries.sort((a, b) => a.w - b.w);
    return widthEntries[0].url;
  }

  if (densityEntries.length > 0) {
    const leMax = densityEntries.filter((e) => e.d <= MAX_IMAGE_DENSITY);
    if (leMax.length > 0) {
      leMax.sort((a, b) => b.d - a.d);
      return leMax[0].url;
    }
    densityEntries.sort((a, b) => a.d - b.d);
    return densityEntries[0].url;
  }

  return inline;
}

/**
 * Checks whether a `<picture><source type="...">` MIME type is decodable by Kuu's
 * desktop Rust media cache (`image` crate supports PNG/JPEG/WebP/GIF, NOT AVIF/HEIC/SVG).
 */
function isSupportedDesktopSourceType(rawType: string): boolean {
  const type = rawType.trim().toLowerCase();
  if (!type) return true;
  return (
    type === "image/jpeg" ||
    type === "image/jpg" ||
    type === "image/png" ||
    type === "image/webp" ||
    type === "image/gif"
  );
}

function isUnsupportedDesktopImageUrl(url: string): boolean {
  try {
    const parsed = new URL(url);
    const pathLower = parsed.pathname.toLowerCase();
    if (
      pathLower.endsWith(".avif") ||
      pathLower.endsWith(".heic") ||
      pathLower.endsWith(".heif") ||
      pathLower.endsWith(".jxl") ||
      pathLower.endsWith(".svg")
    ) {
      return true;
    }
    const fm = (parsed.searchParams.get("fm") || parsed.searchParams.get("format") || "").toLowerCase();
    if (fm === "avif" || fm === "heic" || fm === "heif" || fm === "jxl" || fm === "svg") {
      return true;
    }
    return false;
  } catch {
    return false;
  }
}

/**
 * Resolves the single best safe HTTP(S) URL for an `<img>` element, checking:
 * 1. Lazy high-res attributes (`data-actualsrc`, `data-original`, `data-src`, ...)
 * 2. `<picture><source srcset>` sibling candidates (strictly desktop-supported raster types)
 * 3. `data-srcset` / `data-lazy-srcset` / `srcset`
 * 4. Standard `src` attribute
 */
export function extractBestImageUrl(img: Element, baseUrl?: string): string | null {
  if (isTrackingPixelElement(img)) return null;

  // A preprocessed data URI is a last resort, including within srcset.
  let inline: string | null = null;
  const acceptUrl = (candidate: string | null): string | null => {
    if (!candidate) return null;
    if (candidate.startsWith("https://kuu-inline.invalid/")) {
      inline ??= candidate;
      return null;
    }
    if (isTrackingPixelUrl(candidate)) return null;
    return candidate;
  };

  // 1. Check explicit lazy high-res attributes first (WeChat / Zhihu / blogs)
  for (const attr of LAZY_IMAGE_ATTRS) {
    const val = img.getAttribute(attr);
    if (val && !isPlaceholderSrc(val)) {
      const resolved = acceptUrl(resolveSafeHttpUrl(val, baseUrl));
      if (resolved) return resolved;
    }
  }

  // 2. Check <picture> parent <source> candidates — ONLY accept desktop-decodable formats
  // (PNG/JPEG/WebP/GIF) AND reject untyped AVIF/HEIC/SVG URLs so fallback JPEG/PNG wins (P2-3).
  const parent = img.parentElement;
  if (parent && parent.tagName.toLowerCase() === "picture") {
    const sources = Array.from(parent.querySelectorAll("source"));
    for (const source of sources) {
      const type = source.getAttribute("type") || "";
      if (!isSupportedDesktopSourceType(type)) continue;
      const rawSrcset =
        source.getAttribute("data-srcset") ||
        source.getAttribute("data-lazy-srcset") ||
        source.getAttribute("srcset");
      if (!rawSrcset) continue;
      const picked = acceptUrl(pickBestSrcsetCandidate(rawSrcset, baseUrl));
      if (picked && !isUnsupportedDesktopImageUrl(picked)) return picked;
    }
  }

  // 3. Check srcset attributes on the <img> itself
  for (const attr of LAZY_SRCSET_ATTRS) {
    const rawSrcset = img.getAttribute(attr);
    if (rawSrcset) {
      const picked = acceptUrl(pickBestSrcsetCandidate(rawSrcset, baseUrl));
      if (picked) return picked;
    }
  }

  // 4. Fallback to regular src
  const rawSrc = img.getAttribute("src");
  if (rawSrc && !isPlaceholderSrc(rawSrc)) {
    const resolved = acceptUrl(resolveSafeHttpUrl(rawSrc, baseUrl));
    if (resolved) return resolved;
  }

  return inline;
}

export function sanitizeMarkdownAlt(alt: string | null | undefined): string {
  if (!alt) return "";
  return alt
    .replace(/\r?\n/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .replace(/\\/g, "\\\\")
    .replace(/`/g, "\\`")
    .replace(/\[/g, "\\[")
    .replace(/\]/g, "\\]");
}

export function escapeMarkdownDestinationUrl(url: string): string {
  return url
    .replace(/</g, "%3C")
    .replace(/>/g, "%3E")
    .replace(/ /g, "%20")
    .replace(/\t/g, "%09")
    .replace(/\r/g, "")
    .replace(/\n/g, "");
}

export function formatMarkdownImage(alt: string | null | undefined, url: string): string {
  const safeAlt = sanitizeMarkdownAlt(alt);
  const safeUrl = escapeMarkdownDestinationUrl(url);
  return `![${safeAlt}](<${safeUrl}>)`;
}
