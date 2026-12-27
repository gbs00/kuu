import Defuddle from "defuddle";
import type { DefuddleResponse } from "defuddle";

export interface GuardedDefuddleResult {
  parsed: DefuddleResponse;
  hadInternalError: boolean;
  usedFallbackResponse: boolean;
  selectedBodyRoot: boolean;
  privateHooksAttached: boolean;
  errors: string[];
}

export interface QualityAssessment {
  accepted: boolean;
  reason?: string;
  visibleChars: number;
  selectedBodyRoot: boolean;
}

export const blockedFetch: typeof globalThis.fetch = async () => {
  throw new Error("Network access is disabled in offline Defuddle extraction");
};

/**
 * Checks if Defuddle serialized a top-level `<body>` container (which happens both on
 * `_fallbackResponse()` and on normal-path `BODY` main-content selection).
 */
export function detectBodyRootHtml(contentHtml: string): boolean {
  const trimmed = contentHtml.trim();
  return /^<body(?:\s[^>]*)?>/i.test(trimmed);
}

/**
 * Strips Markdown formatting, code fences, image tags, and URLs to measure real visible prose chars.
 * Cover-only Markdown (`![](<...>)`) yields 0 visible chars.
 */
export function countVisibleMarkdownChars(markdown: string): number {
  const stripped = markdown
    .replace(/!\[[^\]]*\]\(<[^>]*>\)/g, " ")
    .replace(/!\[[^\]]*\]\([^)]*\)/g, " ")
    .replace(/\[([^\]]*)\]\(<[^>]*>\)/g, "$1")
    .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/^#{1,6}\s+/gm, " ")
    .replace(/[`*_~>|\\-]/g, " ")
    .replace(/\s+/g, " ")
    .trim();
  return Array.from(stripped).length;
}

/**
 * Runs Defuddle@0.19.13 synchronously with offline guardrails and runtime instance-level
 * observation of `_recordError` and `_fallbackResponse` (without extending/overriding TS private
 * members and without enabling `debug: true` which alters DOM cleanup).
 */
export function runGuardedDefuddle(doc: Document, url: string): GuardedDefuddleResult {
  const instance = new Defuddle(doc, {
    url,
    useAsync: false,
    debug: false,
    fetch: blockedFetch,
  });

  let hadInternalError = false;
  let usedFallbackResponse = false;
  const errors: string[] = [];

  const internal = instance as unknown as Record<string, unknown>;
  let hooksAttached = 0;

  if (typeof internal._recordError === "function") {
    const origRecordError = internal._recordError as (err: unknown) => unknown;
    internal._recordError = function wrappedRecordError(err: unknown) {
      hadInternalError = true;
      errors.push(String(err));
      return origRecordError.call(instance, err);
    };
    hooksAttached++;
  }

  if (typeof internal._fallbackResponse === "function") {
    const origFallbackResponse = internal._fallbackResponse as (startTime: number) => unknown;
    internal._fallbackResponse = function wrappedFallbackResponse(startTime: number) {
      usedFallbackResponse = true;
      return origFallbackResponse.call(instance, startTime);
    };
    hooksAttached++;
  }

  const parsed = instance.parse();

  // Also inspect `_parseErrors` Set in case an internal path recorded errors directly
  const parseErrors = internal._parseErrors;
  if (parseErrors instanceof Set && parseErrors.size > 0) {
    hadInternalError = true;
    for (const err of parseErrors) {
      const msg = String(err);
      if (!errors.includes(msg)) errors.push(msg);
    }
  }

  const contentHtml = (parsed.content || "").trim();
  const selectedBodyRoot = detectBodyRootHtml(contentHtml);

  return {
    parsed,
    hadInternalError,
    usedFallbackResponse,
    selectedBodyRoot,
    privateHooksAttached: hooksAttached === 2,
    errors,
  };
}

/**
 * Single-pass DOM text statistics that separate link text from non-link prose without
 * double-counting nested `<li>`/`<p>` elements (P1-1).
 */
function measureDomTextMetrics(root: Element): {
  totalChars: number;
  linkChars: number;
  nonLinkProseChars: number;
} {
  let totalChars = 0;
  let linkChars = 0;
  let nonLinkProseChars = 0;

  const walk = (node: Node, inLink: boolean, inProseBlock: boolean) => {
    if (node.nodeType === 3) {
      const trimmed = (node.textContent || "").replace(/\s+/g, " ").trim();
      if (!trimmed) return;
      const len = Array.from(trimmed).length;
      totalChars += len;
      if (inLink) {
        linkChars += len;
      } else if (inProseBlock) {
        nonLinkProseChars += len;
      }
      return;
    }
    if (node.nodeType !== 1) return;
    const el = node as Element;
    const tag = el.nodeName.toUpperCase();
    if (
      tag === "SCRIPT" ||
      tag === "STYLE" ||
      tag === "NOSCRIPT" ||
      tag === "SVG" ||
      tag === "NAV" ||
      tag === "HEADER" ||
      tag === "FOOTER" ||
      tag === "ASIDE" ||
      tag === "FORM" ||
      tag === "BUTTON"
    ) {
      return;
    }
    const nextInLink = inLink || tag === "A";
    const nextInProse =
      inProseBlock ||
      tag === "P" ||
      tag === "BLOCKQUOTE" ||
      tag === "PRE" ||
      tag === "LI" ||
      tag === "DD" ||
      tag === "FIGCAPTION";
    const children = node.childNodes;
    for (let i = 0; i < children.length; i++) {
      walk(children[i], nextInLink, nextInProse);
    }
  };

  walk(root, false, false);
  return { totalChars, linkChars, nonLinkProseChars };
}

/**
 * Evaluates extracted DOM + Markdown quality so silent Defuddle failures or nav/link-directory
 * dumps never overwrite an existing RSS summary.
 * Clean simple pages whose main content lives directly inside `<body>` are allowed through.
 */
export function assessExtractedQuality(
  contentRoot: Element,
  markdownWithoutCover: string,
  signals: {
    hadInternalError: boolean;
    usedFallbackResponse: boolean;
    selectedBodyRoot: boolean;
  }
): QualityAssessment {
  const visibleChars = countVisibleMarkdownChars(markdownWithoutCover);

  if (signals.hadInternalError) {
    return {
      accepted: false,
      reason: "defuddle_internal_error",
      visibleChars,
      selectedBodyRoot: signals.selectedBodyRoot,
    };
  }

  if (signals.usedFallbackResponse) {
    return {
      accepted: false,
      reason: "defuddle_fallback_response",
      visibleChars,
      selectedBodyRoot: signals.selectedBodyRoot,
    };
  }

  if (visibleChars < 40) {
    return {
      accepted: false,
      reason: "insufficient_visible_text",
      visibleChars,
      selectedBodyRoot: signals.selectedBodyRoot,
    };
  }

  const { totalChars, linkChars, nonLinkProseChars } = measureDomTextMetrics(contentRoot);
  const linkRatio = totalChars > 0 ? linkChars / totalChars : 0;
  const hasUnstrippedChrome = Boolean(
    contentRoot.querySelector(
      "nav, header, footer, aside, [role='navigation'], [role='banner'], [role='contentinfo']"
    )
  );

  // P1-1: Reject pure link-directory pages (e.g. <ul><li><a href="...">Long Title</a></li></ul>)
  // even when link titles alone total hundreds of characters.
  if (nonLinkProseChars < 40 && linkRatio > 0.5) {
    return {
      accepted: false,
      reason: "link_directory_no_prose",
      visibleChars,
      selectedBodyRoot: signals.selectedBodyRoot,
    };
  }

  if (signals.selectedBodyRoot) {
    if (hasUnstrippedChrome && nonLinkProseChars < 160) {
      return {
        accepted: false,
        reason: "body_root_unstripped_chrome",
        visibleChars,
        selectedBodyRoot: true,
      };
    }
    if (totalChars >= 180 && linkRatio > 0.65 && nonLinkProseChars < 160) {
      return {
        accepted: false,
        reason: "body_root_link_dump",
        visibleChars,
        selectedBodyRoot: true,
      };
    }
  } else if (totalChars >= 240 && linkRatio > 0.78 && nonLinkProseChars < 100) {
    return {
      accepted: false,
      reason: "extreme_link_density",
      visibleChars,
      selectedBodyRoot: false,
    };
  }

  return {
    accepted: true,
    visibleChars,
    selectedBodyRoot: signals.selectedBodyRoot,
  };
}
