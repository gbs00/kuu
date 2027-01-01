import type { ArticleSummary } from "@kuu/shared";

export function isInternalSource(parsed: URL): boolean {
  return parsed.protocol === "kuu-local:" ||
    parsed.hostname.toLowerCase().replace(/\.+$/, "") === "notes.kuu.local";
}

export function publicSource(url: string): string | null {
  try {
    const parsed = new URL(url);
    if (!/^https?:$/.test(parsed.protocol) || parsed.username || parsed.password) return null;
    if (isInternalSource(parsed)) return null;
    return url;
  } catch {
    return null;
  }
}

export function articleDates(item: Pick<ArticleSummary, "clippedAt" | "publishedAt">, year = new Date().getFullYear()) {
  const format = (value: number | string | null) => {
    if (value == null) return "";
    const dayOnly = typeof value === "string" && /^\d{4}-\d{2}-\d{2}$/.test(value);
    const d = new Date(dayOnly ? value + "T12:00:00" : value);
    if (!Number.isFinite(d.getTime())) return "";
    const date = [d.getFullYear(), String(d.getMonth() + 1).padStart(2, "0"), String(d.getDate()).padStart(2, "0")].join("-");
    return dayOnly && date !== value ? "" : date;
  };
  const short = (date: string) => date.startsWith(year + "-") ? date.slice(5) : date;
  const published = format(item.publishedAt);
  const clipped = format(item.clippedAt);
  return {
    published: short(published),
    clipped: short(clipped),
    title: [published && "发布于 " + published, clipped && "剪存于 " + clipped].filter(Boolean).join("\n"),
  };
}

// Match Rust str::trim (Unicode White_Space includes NEL, excludes BOM).
export function trimNote(text: string): string {
  return text.replace(/^\p{White_Space}+|\p{White_Space}+$/gu, "");
}

export function markdownQuote(quote: string, article: ArticleSummary, note?: string) {
  const block = (s: string) => s.replace(/\r\n?|\n/g, "\n> ");
  const title = article.displayTitle.replace(/\s+/g, " ").replace(/[\\[\]]/g, "\\$&");
  const url = publicSource(article.originalUrl);
  const source = url ? "[" + title + "](<" + new URL(url).href + ">)" : title;
  return (
    "> " +
    block(quote) +
    (note && trimNote(note) ? "\n>\n> 批注：" + block(trimNote(note)) : "") +
    "\n>\n> — " +
    source
  );
}
