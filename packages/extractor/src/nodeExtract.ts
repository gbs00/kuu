import { parseHTML } from "linkedom";
import {
  assessExtractedQuality,
  runGuardedDefuddle,
} from "./defuddleAdapter.js";
import { htmlToMarkdownWithImages, type ImageSlot } from "./markdown.js";
import { preprocessDocument } from "./preprocessors.js";
import {
  formatMarkdownImage,
  MAX_MARKDOWN_BYTES,
  MAX_RSS_IMAGES_PER_ARTICLE,
  resolveDocumentBaseUrl,
  resolveSafeHttpUrl,
  truncateUtf8Bytes,
} from "./srcset.js";

export interface NodeFullTextResult {
  ok: boolean;
  markdown: string;
  imageUrls: string[];
  slots?: ImageSlot[];
  reason?: string;
}

/**
 * Parses a full HTML page in Node/linkedom without mutating globalThis (`defaultView` proxy).
 * Applies Kuu's shared preprocessors, guarded synchronous Defuddle@0.19.13 extraction,
 * unified Turndown Markdown + image collection, and desktop RSS cover semantics.
 */
export function extractFullTextFromHtml(
  rawHtml: string,
  pageUrl: string,
  options: { allowMetadataCover?: boolean; rssFullText?: boolean; slotPrefix?: string } = {}
): NodeFullTextResult {
  if (!rawHtml || !rawHtml.trim()) {
    return { ok: false, markdown: "", imageUrls: [], reason: "empty_html" };
  }

  const parsedDom = parseHTML(rawHtml);
  const doc = parsedDom.document as unknown as Document;

  // Apply minimal per-document polyfills WITHOUT writing to linkedom's globalThis Proxy (P2-1).
  const mutableDoc = doc as unknown as {
    styleSheets?: unknown[];
    URL?: string;
  };
  if (!mutableDoc.styleSheets) {
    mutableDoc.styleSheets = [];
  }
  Object.defineProperty(doc, "defaultView", {
    value: {
      document: doc,
      getComputedStyle: () => ({ display: "" }),
    },
    configurable: true,
  });
  mutableDoc.URL = pageUrl;

  // Compute effectiveBaseUrl ONCE from original pageUrl + <base href> (P1-4).
  const effectiveBaseUrl = resolveDocumentBaseUrl(doc, pageUrl);

  // Capture og:image / twitter:image before Defuddle strips <head>
  const metaImageEl = doc.querySelector(
    'meta[property="og:image"], meta[name="twitter:image"]'
  );
  const ogImageRaw = metaImageEl?.getAttribute("content")?.trim() || null;

  // Pass original `pageUrl` for site hostname detection AND pre-resolved `effectiveBaseUrl`
  // so relative `<base href>` is never applied twice (P1-4).
  // Defuddle can unwrap layout tables. Apply the standalone exclusion
  // before it loses the original ancestry of a cell image.
  if (!options.rssFullText) {
    doc.querySelectorAll("table img").forEach((image) => image.remove());
  }
  preprocessDocument(doc, pageUrl, effectiveBaseUrl);

  // Pass original `pageUrl` to Defuddle so its own `<base href>` handling also resolves once.
  const guarded = runGuardedDefuddle(doc, pageUrl);
  const contentHtml = (guarded.parsed.content || "").trim();
  if (!contentHtml) {
    return {
      ok: false,
      markdown: "",
      imageUrls: [],
      reason: guarded.hadInternalError
        ? "defuddle_internal_error"
        : guarded.usedFallbackResponse
          ? "defuddle_fallback_response"
          : "empty_content",
    };
  }

  // Parse cleaned content HTML into a fresh container DOM node
  const contentDom = parseHTML(
    `<!doctype html><html><body><div id="kuu-extracted-root">${contentHtml}</div></body></html>`
  );
  const contentRoot = (contentDom.document as unknown as Document).getElementById(
    "kuu-extracted-root"
  );
  if (!contentRoot) {
    return { ok: false, markdown: "", imageUrls: [], reason: "content_root_missing" };
  }

  const converted = htmlToMarkdownWithImages(contentRoot, {
    baseUrl: effectiveBaseUrl,
    maxImages: MAX_RSS_IMAGES_PER_ARTICLE,
    rssFullText: options.rssFullText ?? false,
    slotPrefix: options.slotPrefix,
    maxMarkdownBytes: MAX_MARKDOWN_BYTES,
  });

  const quality = assessExtractedQuality(contentRoot, converted.markdown, {
    hadInternalError: guarded.hadInternalError,
    usedFallbackResponse: guarded.usedFallbackResponse,
    selectedBodyRoot: guarded.selectedBodyRoot,
  });

  if (!quality.accepted) {
    return {
      ok: false,
      markdown: "",
      imageUrls: [],
      reason: quality.reason || "quality_rejected",
    };
  }

  let markdown = converted.markdown;
  const imageUrls = converted.imageUrls;

  // Preserve the standalone API's optional metadata cover. The RSS worker
  // accepts only images emitted from the extracted article body.
  if (!options.rssFullText && options.allowMetadataCover !== false && imageUrls.length === 0) {
    const coverCandidate = guarded.parsed.image?.trim() || ogImageRaw;
    const resolvedCover = resolveSafeHttpUrl(coverCandidate, effectiveBaseUrl);
    if (resolvedCover && !/(^|\.)invalid$/.test(new URL(resolvedCover).hostname.replace(/\.+$/, ""))) {
      const prefix = formatMarkdownImage("", resolvedCover);
      markdown = markdown
        ? truncateUtf8Bytes(`${prefix}\n\n${markdown}`, MAX_MARKDOWN_BYTES)
        : prefix;
      imageUrls.push(resolvedCover);
    }
  }

  return {
    ok: true,
    markdown,
    imageUrls,
    ...(converted.slots ? { slots: converted.slots } : {}),
  };
}
