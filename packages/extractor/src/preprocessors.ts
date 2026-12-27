import {
  extractBestImageUrl,
  LAZY_IMAGE_ATTRS,
  LAZY_SRCSET_ATTRS,
  resolveDocumentBaseUrl,
  resolveSafeHttpUrl,
} from "./srcset.js";

export interface PreprocessorMetadata {
  title?: string;
  author?: string;
  siteName?: string;
  publishedAt?: string;
}

function unwrapRedirectLink(href: string): string {
  try {
    const u = new URL(href);
    if (u.hostname === "link.zhihu.com" || u.hostname === "link.juejin.cn") {
      // URLSearchParams.get() already performs single URL decoding; do NOT double-decode
      const target = u.searchParams.get("target");
      if (target) {
        const parsedTarget = new URL(target);
        if (parsedTarget.protocol === "http:" || parsedTarget.protocol === "https:") {
          return parsedTarget.toString();
        }
      }
    }
    return href;
  } catch {
    return href;
  }
}

function preprocessWechat(doc: Document): PreprocessorMetadata {
  const meta: PreprocessorMetadata = { siteName: "微信公众号" };

  const titleEl = doc.querySelector("#activity-name");
  if (titleEl?.textContent?.trim()) {
    meta.title = titleEl.textContent.trim();
  }

  const authorEl = doc.querySelector("#js_name") ?? doc.querySelector(".rich_media_meta_text");
  if (authorEl?.textContent?.trim()) {
    meta.author = authorEl.textContent.trim();
  }

  const pubEl = doc.querySelector("#publish_time");
  if (pubEl?.textContent?.trim()) {
    meta.publishedAt = pubEl.textContent.trim();
  }

  // Remove WeChat noise blocks (QR footers, copyright widgets, hidden scripts)
  const noiseSelectors = [
    ".qr_code_pc",
    "#js_pc_qr_code",
    ".reward_area",
    ".like_area",
    "#js_tags",
    ".rich_media_tool",
  ];
  for (const selector of noiseSelectors) {
    doc.querySelectorAll(selector).forEach((el) => el.remove());
  }

  // Ensure #js_content is visible (WeChat sometimes sets visibility: hidden before hydration)
  const jsContent = doc.querySelector("#js_content");
  if (jsContent) {
    jsContent.removeAttribute("style");
  }

  return meta;
}

function preprocessZhihu(doc: Document): PreprocessorMetadata {
  const meta: PreprocessorMetadata = { siteName: "知乎" };

  doc.querySelectorAll("noscript").forEach((ns) => {
    // Some Zhihu lazy images have fallback inside noscript, remove duplicates if sibling img exists
    if (ns.previousElementSibling?.tagName === "IMG") {
      ns.remove();
    }
  });

  return meta;
}

function preprocessJike(doc: Document): PreprocessorMetadata {
  const meta: PreprocessorMetadata = { siteName: "即刻" };
  const authorEl = doc.querySelector('meta[name="author"]');
  const content = authorEl?.getAttribute("content")?.trim();
  if (content) {
    meta.author = content;
  }
  return meta;
}

/**
 * Normalizes Zhihu `data-formula` (including `<img data-formula="...">`, `<span data-formula="...">`)
 * and KaTeX wrappers into standard `<math data-latex="...">` BEFORE Defuddle runs so Defuddle's
 * sanitizer never strips `data-formula` and Turndown's image rule never swallows formula `<img>` (P2-5).
 */
function normalizeMathElementsForDefuddle(doc: Document): void {
  const formulaEls = Array.from(
    doc.querySelectorAll("[data-formula], .katex-display, .katex")
  );
  for (const el of formulaEls) {
    // Skip nested `.katex` already handled inside an outer `.katex-display`
    if (!el.parentNode) continue;
    const directFormula = el.getAttribute("data-formula")?.trim();
    const annotation = el.querySelector('annotation[encoding="application/x-tex"]');
    const tex = (directFormula || annotation?.textContent || "").trim();
    if (!tex) continue;

    const tag = el.tagName.toUpperCase();
    const isDisplay =
      el.classList?.contains("katex-display") ||
      tag === "DIV" ||
      el.getAttribute("data-display") === "true" ||
      (directFormula !== undefined && el.classList?.contains("ztext-math") && tex.includes("\\begin{"));

    const mathEl = doc.createElement("math");
    mathEl.setAttribute("data-latex", tex);
    mathEl.setAttribute("display", isDisplay ? "block" : "inline");
    // Provide non-empty textContent so neither Defuddle empty-element pruning nor Turndown blank rules drop it
    mathEl.textContent = tex;
    el.parentNode.replaceChild(mathEl, el);
  }
}

/**
 * Preprocesses a document in place.
 *
 * `pageUrl` MUST always be the original page URL (used for site-specific hostname matching).
 * `resolvedBaseUrl` is optional; when omitted it is derived ONCE from `<base href>` + `pageUrl`
 * so relative `<base href>` is never applied twice (P1-4).
 */
export function preprocessDocument(
  doc: Document,
  pageUrl: string,
  resolvedBaseUrl?: string
): PreprocessorMetadata {
  const effectiveBaseUrl = resolvedBaseUrl ?? resolveDocumentBaseUrl(doc, pageUrl);
  let meta: PreprocessorMetadata = {};
  let hostname = "";
  try {
    hostname = new URL(pageUrl).hostname.toLowerCase();
  } catch {
    hostname = "";
  }

  if (hostname === "mp.weixin.qq.com") {
    meta = preprocessWechat(doc);
  } else if (hostname.endsWith("zhihu.com")) {
    meta = preprocessZhihu(doc);
  } else if (hostname.endsWith("okjike.com")) {
    meta = preprocessJike(doc);
  }

  // Standardize data-formula / KaTeX nodes before Defuddle strips non-whitelisted data-* attributes
  normalizeMathElementsForDefuddle(doc);

  // Select best desktop-supported high-resolution candidate (lazy attrs, <picture><source srcset>,
  // srcset, src) BEFORE removing lazy/srcset attributes and <picture><source> siblings so Defuddle
  // cannot later overwrite our chosen candidate with an unsupported AVIF <source> (P2-3, P2-4).
  doc.querySelectorAll("img").forEach((img) => {
    const bestUrl = extractBestImageUrl(img, effectiveBaseUrl);
    if (bestUrl) {
      img.setAttribute("src", bestUrl);
    } else {
      img.removeAttribute("src");
    }

    const parent = img.parentElement;
    if (parent && parent.tagName.toLowerCase() === "picture") {
      parent.querySelectorAll("source").forEach((source) => source.remove());
    }

    for (const attr of LAZY_IMAGE_ATTRS) {
      img.removeAttribute(attr);
    }
    for (const attr of LAZY_SRCSET_ATTRS) {
      img.removeAttribute(attr);
    }
  });

  // Normalize links against effectiveBaseUrl and unwrap known Chinese redirect wrappers
  doc.querySelectorAll("a[href]").forEach((anchor) => {
    const rawHref = anchor.getAttribute("href");
    if (!rawHref) return;
    const resolved = resolveSafeHttpUrl(rawHref, effectiveBaseUrl);
    if (resolved) {
      anchor.setAttribute("href", unwrapRedirectLink(resolved));
    }
  });

  return meta;
}
