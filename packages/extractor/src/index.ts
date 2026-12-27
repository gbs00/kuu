import {
  canonicalizeUrl,
  estimateReadingStats,
  type ClipImageCandidate,
  type ClipPayload,
} from "@kuu/shared";
import { runGuardedDefuddle } from "./defuddleAdapter.js";
import { htmlToMarkdownWithImages } from "./markdown.js";
import { preprocessDocument } from "./preprocessors.js";
import {
  MAX_CLIP_IMAGES_PER_ARTICLE,
  resolveDocumentBaseUrl,
  resolveSafeHttpUrl,
} from "./srcset.js";

export interface ExtractOptions {
  url: string;
  tags?: string[];
  status?: "inbox" | "library";
}

export interface ExtractionResult {
  payload: ClipPayload;
  canonicalUrl: string;
  wordCount: number;
  readingTimeMin: number;
  imageCount: number;
}

function collectImageMetadataMap(
  docFactory: Document,
  html: string,
  baseUrl: string
): Map<string, { alt?: string; width?: number; height?: number }> {
  const container = docFactory.createElement("div");
  container.innerHTML = html;
  const metaMap = new Map<string, { alt?: string; width?: number; height?: number }>();

  container.querySelectorAll("img").forEach((img) => {
    const resolved = resolveSafeHttpUrl(img.getAttribute("src"), baseUrl);
    if (!resolved || metaMap.has(resolved)) return;
    const width = Number(img.getAttribute("width")) || undefined;
    const height = Number(img.getAttribute("height")) || undefined;
    metaMap.set(resolved, {
      alt: img.getAttribute("alt") || undefined,
      width,
      height,
    });
  });

  return metaMap;
}

function buildExcerpt(markdown: string, fallback?: string | null): string {
  if (fallback && fallback.trim().length >= 20) {
    return fallback.trim().slice(0, 260);
  }
  const plain = markdown
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/!\[[^\]]*\]\(<[^>]*>\)/g, " ")
    .replace(/!\[[^\]]*\]\([^)]*\)/g, " ")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/[#>*_`~|-]/g, " ")
    .replace(/\s+/g, " ")
    .trim();
  return plain.slice(0, 260);
}

/**
 * Extracts clean article content from a browser or JSDOM Document without mutating the source document.
 */
export function extractArticleFromDocument(
  sourceDocument: Document,
  options: ExtractOptions
): ExtractionResult {
  const canonicalUrl = canonicalizeUrl(options.url);

  // Clone so live user tabs are never mutated
  const cloned = sourceDocument.cloneNode(true) as Document;
  const effectiveBaseUrl = resolveDocumentBaseUrl(cloned, options.url);
  // Keep original pageUrl separate from resolved effectiveBaseUrl (P1-4)
  const siteMeta = preprocessDocument(cloned, options.url, effectiveBaseUrl);

  const guarded = runGuardedDefuddle(cloned, options.url);
  const parsed = guarded.parsed;

  const contentHtml = (parsed.content || "").trim();
  const converted = contentHtml
    ? htmlToMarkdownWithImages(contentHtml, {
        baseUrl: effectiveBaseUrl,
        // Preserve full 60-image clip budget expected by desktop clip ingest (P1-3)
        maxImages: MAX_CLIP_IMAGES_PER_ARTICLE,
      })
    : { markdown: "", imageUrls: [] };

  const contentMarkdown = converted.markdown;

  const title =
    siteMeta.title ||
    parsed.title?.trim() ||
    sourceDocument.title?.trim() ||
    new URL(canonicalUrl).hostname;

  const author = siteMeta.author || parsed.author?.trim() || null;
  const siteName =
    siteMeta.siteName || parsed.site?.trim() || new URL(canonicalUrl).hostname;
  const publishedAt = siteMeta.publishedAt || parsed.published?.trim() || null;

  const metaMap = contentHtml
    ? collectImageMetadataMap(cloned, contentHtml, effectiveBaseUrl)
    : new Map<string, { alt?: string; width?: number; height?: number }>();

  const images: ClipImageCandidate[] = converted.imageUrls.map((url) => {
    const meta = metaMap.get(url);
    return {
      originalUrl: url,
      alt: meta?.alt,
      width: meta?.width,
      height: meta?.height,
    };
  });

  // Keep total clip image candidates strictly within MAX_CLIP_IMAGES_PER_ARTICLE (60)
  // without displacing rendered body images (P2-1).
  if (parsed.image && images.length < MAX_CLIP_IMAGES_PER_ARTICLE) {
    const lead = resolveSafeHttpUrl(parsed.image, effectiveBaseUrl);
    if (lead && !images.some((i) => i.originalUrl === lead)) {
      images.unshift({ originalUrl: lead, alt: title });
    }
  }

  const excerpt = buildExcerpt(contentMarkdown, parsed.description);
  const { wordCount, readingTimeMin } = estimateReadingStats(contentMarkdown);

  const payload: ClipPayload = {
    url: options.url,
    title,
    author,
    siteName,
    publishedAt,
    excerpt,
    contentMarkdown,
    contentHtml,
    tags: options.tags ?? [],
    status: options.status ?? "inbox",
    sourceType: "clip",
    images,
  };

  return {
    payload,
    canonicalUrl,
    wordCount,
    readingTimeMin,
    imageCount: images.length,
  };
}

export * from "./preprocessors.js";
export * from "./markdown.js";
export * from "./srcset.js";
export * from "./defuddleAdapter.js";
