import { extractArticleFromDocument } from "@kuu/extractor";

(() => {
  const result = extractArticleFromDocument(document, {
    url: window.location.href,
  });
  const requestId = `${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  (window as unknown as Record<string, unknown>).__KUU_LAST_EXTRACTION__ = {
    requestId,
    url: window.location.href,
    result,
  };
})();
