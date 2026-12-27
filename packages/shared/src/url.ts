const GLOBAL_TRACKING_PARAMS = new Set([
  "utm_source",
  "utm_medium",
  "utm_campaign",
  "utm_term",
  "utm_content",
  "utm_id",
  "spm",
  "isappinstalled",
  "fbclid",
  "gclid",
  "msclkid",
  "mc_cid",
  "mc_eid",
  "vd_source",
  "share_token",
  "share_source",
  "share_from",
]);

const WECHAT_ESSENTIAL_PARAMS = new Set(["__biz", "mid", "idx", "sn"]);

function isSpaHashRoute(hash: string): boolean {
  return hash.startsWith("#/") || hash.startsWith("#!/");
}

export function canonicalizeUrl(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) {
    throw new Error("URL must not be empty");
  }
  if (trimmed.length > 4096) {
    throw new Error("URL exceeds maximum length of 4096 characters");
  }

  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw new Error(`Invalid URL: ${trimmed}`);
  }

  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error(`Unsupported URL protocol: ${parsed.protocol}`);
  }

  // Preserve SPA hash routes (#/... or #!/...), strip ordinary anchor fragments (#section-1, #rd)
  if (!isSpaHashRoute(parsed.hash)) {
    parsed.hash = "";
  }
  parsed.hostname = parsed.hostname.toLowerCase();

  if (
    (parsed.protocol === "http:" && parsed.port === "80") ||
    (parsed.protocol === "https:" && parsed.port === "443")
  ) {
    parsed.port = "";
  }

  const isWechatArticle =
    parsed.hostname === "mp.weixin.qq.com" && parsed.pathname.startsWith("/s");

  const keptParams: Array<[string, string]> = [];
  for (const [k, v] of parsed.searchParams.entries()) {
    const lower = k.toLowerCase();
    if (isWechatArticle) {
      if (WECHAT_ESSENTIAL_PARAMS.has(k)) {
        keptParams.push([k, v]);
      }
      continue;
    }
    if (GLOBAL_TRACKING_PARAMS.has(lower) || lower.startsWith("utm_")) {
      continue;
    }
    keptParams.push([k, v]);
  }

  keptParams.sort(([ka, va], [kb, vb]) =>
    ka === kb ? va.localeCompare(vb) : ka.localeCompare(kb)
  );

  parsed.search = "";
  for (const [k, v] of keptParams) {
    parsed.searchParams.append(k, v);
  }

  if (parsed.pathname.length > 1 && parsed.pathname.endsWith("/")) {
    parsed.pathname = parsed.pathname.replace(/\/+$/, "");
  }

  return parsed.toString();
}

/**
 * Mirrors Rust `url_norm::estimate_reading_stats` 1:1:
 * - CJK characters in U+4E00..=U+9FFF, U+3400..=U+4DBF, U+F900..=U+FAFF count 1 each
 * - Contiguous ASCII alphanumeric sequences (`[0-9A-Za-z]+`) count 1 word each
 * - Punctuation (including CJK punctuation like `，` / `。`) and whitespace do NOT count as words
 */
export function estimateReadingStats(markdown: string): {
  wordCount: number;
  readingTimeMin: number;
} {
  let cjkCount = 0;
  let latinWords = 0;
  let inWord = false;

  for (let i = 0; i < markdown.length; ) {
    const cp = markdown.codePointAt(i)!;
    i += cp > 0xffff ? 2 : 1;

    if (
      (cp >= 0x4e00 && cp <= 0x9fff) ||
      (cp >= 0x3400 && cp <= 0x4dbf) ||
      (cp >= 0xf900 && cp <= 0xfaff)
    ) {
      cjkCount += 1;
      inWord = false;
    } else if (
      (cp >= 0x30 && cp <= 0x39) ||
      (cp >= 0x41 && cp <= 0x5a) ||
      (cp >= 0x61 && cp <= 0x7a)
    ) {
      if (!inWord) {
        latinWords += 1;
        inWord = true;
      }
    } else {
      inWord = false;
    }
  }

  const wordCount = cjkCount + latinWords;
  const readingTimeMin = Math.max(1, Math.round(cjkCount / 380 + latinWords / 220));
  return { wordCount, readingTimeMin };
}
