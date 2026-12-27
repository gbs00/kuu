import type { ClipPayload } from "@kuu/shared";

const DEFAULT_SERVER = "http://127.0.0.1:24781";
const FETCH_TIMEOUT_MS = 8000;

export interface ExtensionConfig {
  serverUrl: string;
  token: string;
}

export async function getConfig(): Promise<ExtensionConfig> {
  const stored = await chrome.storage.local.get(["kuuServerUrl", "kuuToken"]);
  return {
    serverUrl:
      typeof stored.kuuServerUrl === "string" && stored.kuuServerUrl.trim()
        ? stored.kuuServerUrl.trim().replace(/\/+$/, "")
        : DEFAULT_SERVER,
    token: typeof stored.kuuToken === "string" ? stored.kuuToken.trim() : "",
  };
}

function isAllowedLoopback(urlStr: string): boolean {
  try {
    const u = new URL(urlStr);
    return u.protocol === "http:" && (u.hostname === "127.0.0.1" || u.hostname === "localhost");
  } catch {
    return false;
  }
}

async function fetchLoopbackJson(
  url: string,
  init: RequestInit
): Promise<{ ok: boolean; status: number; data?: Record<string, unknown>; error?: string }> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);
  try {
    const res = await fetch(url, {
      ...init,
      redirect: "error",
      signal: controller.signal,
    });
    const data = (await res.json().catch(() => ({}))) as Record<string, unknown>;
    return { ok: res.ok, status: res.status, data };
  } catch (err) {
    return {
      ok: false,
      status: 0,
      error: err instanceof Error ? err.message : String(err),
    };
  } finally {
    clearTimeout(timer);
  }
}

chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  (async () => {
    try {
      const config = await getConfig();
      if (!isAllowedLoopback(config.serverUrl)) {
        sendResponse({ ok: false, error: "Server URL must be http://127.0.0.1:<port>" });
        return;
      }

      if (message?.type === "KUU_HEALTH") {
        const res = await fetchLoopbackJson(`${config.serverUrl}/health`, { method: "GET" });
        const valid =
          res.ok && res.data?.ok === true && res.data?.app === "Kuu";
        sendResponse({ ok: valid, status: res.status, data: res.data, error: res.error });
        return;
      }

      if (message?.type === "KUU_CHECK_URL") {
        const res = await fetchLoopbackJson(`${config.serverUrl}/api/check-url`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "X-Kuu-Token": config.token,
          },
          body: JSON.stringify({ url: message.url }),
        });
        sendResponse(res);
        return;
      }

      if (message?.type === "KUU_CLIP") {
        const payload = message.payload as ClipPayload;
        const res = await fetchLoopbackJson(`${config.serverUrl}/api/clip`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "X-Kuu-Token": config.token,
          },
          body: JSON.stringify(payload),
        });
        sendResponse(res);
        return;
      }

      sendResponse({ ok: false, error: "Unknown message type" });
    } catch (err) {
      sendResponse({ ok: false, error: err instanceof Error ? err.message : String(err) });
    }
  })();

  return true;
});
