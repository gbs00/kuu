import type { ExtractionResult } from "@kuu/extractor";

const connDot = document.getElementById("conn-dot") as HTMLElement;
const banner = document.getElementById("status-banner") as HTMLElement;
const toggleSettingsBtn = document.getElementById("toggle-settings") as HTMLButtonElement;
const settingsPanel = document.getElementById("settings-panel") as HTMLElement;
const serverUrlInput = document.getElementById("server-url") as HTMLInputElement;
const serverTokenInput = document.getElementById("server-token") as HTMLInputElement;
const clearTokenBtn = document.getElementById("clear-token") as HTMLButtonElement;
const saveSettingsBtn = document.getElementById("save-settings") as HTMLButtonElement;
const titleInput = document.getElementById("article-title") as HTMLInputElement;
const tagsInput = document.getElementById("article-tags") as HTMLInputElement;
const statusSelect = document.getElementById("article-status") as HTMLSelectElement;
const metaRow = document.getElementById("meta-row") as HTMLElement;
const clipBtn = document.getElementById("clip-btn") as HTMLButtonElement;

let extracted: ExtractionResult | null = null;
let desktopHealthy = false;
let authVerified = false;
let saving = false;
let hasStoredToken = false;

function syncClipButtonState() {
  const hasContent = Boolean(extracted && extracted.payload.contentMarkdown.trim().length > 0);
  clipBtn.disabled = saving || !desktopHealthy || !authVerified || !hasContent;
}

function showBanner(kind: "ok" | "warn" | "err", text: string) {
  banner.className = `banner ${kind}`;
  banner.textContent = text;
}

function hideBanner() {
  banner.className = "banner hidden";
  banner.textContent = "";
}

async function checkDesktopAndDedup(tabUrl: string) {
  desktopHealthy = false;
  authVerified = false;
  syncClipButtonState();

  try {
    const health = await chrome.runtime.sendMessage({ type: "KUU_HEALTH" });
    if (!health?.ok) {
      connDot.className = "dot err";
      showBanner("err", "未检测到 Kuu 桌面端，请先启动 Kuu 应用。");
      return;
    }

    desktopHealthy = true;
    connDot.className = "dot ok";

    const dedup = await chrome.runtime.sendMessage({ type: "KUU_CHECK_URL", url: tabUrl });
    if (dedup?.status === 401) {
      authVerified = false;
      showBanner("warn", "请在右上角 ⚙ 填入 Kuu 设置中的本地密钥 Token。");
      settingsPanel.classList.remove("hidden");
      return;
    }

    if (!dedup?.ok) {
      authVerified = false;
      showBanner("err", `连接校验失败：${dedup?.data?.error || dedup?.error || "未知错误"}`);
      return;
    }

    authVerified = true;
    if (dedup.data?.exists) {
      showBanner(
        "warn",
        `该页面已保存在 Kuu（${dedup.data.status || "inbox"}），再次保存会保留已有标签与人工修剪记录。`
      );
    } else {
      hideBanner();
    }
  } catch (err) {
    connDot.className = "dot err";
    showBanner("err", `通信异常：${err instanceof Error ? err.message : String(err)}`);
  } finally {
    syncClipButtonState();
  }
}

async function extractActiveTab() {
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (
      !tab?.id ||
      !tab.url ||
      (!tab.url.startsWith("http://") && !tab.url.startsWith("https://"))
    ) {
      metaRow.textContent = "当前标签页不支持剪存（仅支持 http/https 网页）。";
      syncClipButtonState();
      return;
    }

    await checkDesktopAndDedup(tab.url);

    await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      files: ["content.js"],
    });
    const [{ result: envelope }] = await chrome.scripting.executeScript({
      target: { tabId: tab.id },
      func: () => {
        const w = window as unknown as Record<string, unknown>;
        const captured = w.__KUU_LAST_EXTRACTION__ as
          | { requestId: string; url: string; result: ExtractionResult }
          | undefined;
        // Clear extraction payload from window immediately after reading
        delete w.__KUU_LAST_EXTRACTION__;
        return captured ?? null;
      },
    });

    if (!envelope?.result || !envelope.result.payload.contentMarkdown.trim()) {
      extracted = null;
      metaRow.textContent = "未能提取到有效正文，无法剪存。";
      syncClipButtonState();
      return;
    }

    extracted = envelope.result;
    titleInput.value = extracted.payload.title;
    const parts = [
      extracted.payload.siteName || "",
      extracted.payload.author ? `作者 ${extracted.payload.author}` : "",
      `约 ${extracted.wordCount} 字`,
      `${extracted.imageCount} 张图`,
    ].filter(Boolean);
    metaRow.textContent = parts.join(" · ");
  } catch (err) {
    extracted = null;
    metaRow.textContent = `提取失败：${err instanceof Error ? err.message : String(err)}`;
  } finally {
    syncClipButtonState();
  }
}

function updateTokenPlaceholder() {
  serverTokenInput.value = "";
  serverTokenInput.placeholder = hasStoredToken
    ? "已配置密钥（留空保持不变，输入新密钥可覆盖）"
    : "粘贴 X-Kuu-Token";
  clearTokenBtn.style.display = hasStoredToken ? "inline-flex" : "none";
}

async function loadSettings() {
  try {
    const stored = await chrome.storage.local.get(["kuuServerUrl", "kuuToken"]);
    serverUrlInput.value =
      typeof stored.kuuServerUrl === "string" && stored.kuuServerUrl
        ? stored.kuuServerUrl
        : "http://127.0.0.1:24781";
    // Never prefill stored plaintext token into DOM input value
    hasStoredToken = typeof stored.kuuToken === "string" && stored.kuuToken.trim().length > 0;
  } catch {
    serverUrlInput.value = "http://127.0.0.1:24781";
    hasStoredToken = false;
  }
  updateTokenPlaceholder();
}

toggleSettingsBtn.addEventListener("click", () => {
  settingsPanel.classList.toggle("hidden");
});

clearTokenBtn.addEventListener("click", async () => {
  try {
    await chrome.storage.local.remove("kuuToken");
    hasStoredToken = false;
    updateTokenPlaceholder();
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (tab?.url) {
      await checkDesktopAndDedup(tab.url);
    }
  } catch (err) {
    showBanner("err", `清除密钥失败：${err instanceof Error ? err.message : String(err)}`);
  }
});

saveSettingsBtn.addEventListener("click", async () => {
  try {
    const nextUrl = serverUrlInput.value.trim() || "http://127.0.0.1:24781";
    const typedToken = serverTokenInput.value.trim();
    const patch: Record<string, string> = { kuuServerUrl: nextUrl };
    if (typedToken.length > 0) {
      patch.kuuToken = typedToken;
      hasStoredToken = true;
    }
    await chrome.storage.local.set(patch);
    updateTokenPlaceholder();
    settingsPanel.classList.add("hidden");
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (tab?.url) {
      await checkDesktopAndDedup(tab.url);
    }
  } catch (err) {
    showBanner("err", `保存配置失败：${err instanceof Error ? err.message : String(err)}`);
  }
});

clipBtn.addEventListener("click", async () => {
  if (!extracted || !desktopHealthy || !authVerified || saving) return;
  saving = true;
  clipBtn.textContent = "保存中...";
  syncClipButtonState();

  try {
    const tags = tagsInput.value
      .split(/[,，]/)
      .map((t) => t.trim())
      .filter(Boolean);

    const payload = {
      ...extracted.payload,
      title: titleInput.value.trim() || extracted.payload.title,
      // Omit empty tags so duplicate clips preserve existing user tags
      tags: tags.length > 0 ? tags : undefined,
      status: statusSelect.value as "inbox" | "library",
    };

    const res = await chrome.runtime.sendMessage({ type: "KUU_CLIP", payload });
    if (res?.ok) {
      if (res.data?.mediaQueueFull) {
        showBanner(
          "warn",
          `正文已保存，但图片缓存队列已满，部分图片暂未缓存，可稍后重试：${payload.title}`
        );
        clipBtn.textContent = "重试缓存";
      } else {
        const msg = res.data?.preservedUserEdits
          ? `已保留人工修剪版本：${payload.title}`
          : res.data?.deduplicated
            ? `已去重并更新到 Kuu：${payload.title}`
            : `已保存到 Kuu：${payload.title}`;
        showBanner("ok", msg);
        clipBtn.textContent = "已保存";
      }
    } else {
      showBanner("err", `保存失败：${res?.data?.error || res?.error || "未知错误"}`);
      clipBtn.textContent = "重试保存";
    }
  } catch (err) {
    showBanner("err", `保存异常：${err instanceof Error ? err.message : String(err)}`);
    clipBtn.textContent = "重试保存";
  } finally {
    saving = false;
    syncClipButtonState();
  }
});

(async () => {
  await loadSettings();
  await extractActiveTab();
})();
