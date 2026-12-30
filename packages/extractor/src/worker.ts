import { extractFullTextFromHtml } from "./nodeExtract.js";
import { MAX_MARKDOWN_BYTES, utf8ByteLength } from "./srcset.js";

const MAX_INPUT_HTML_BYTES = 4 * 1024 * 1024;
// 12 MiB accommodates JSON escaping of a 4 MiB HTML payload while remaining strictly bounded.
const MAX_INPUT_LINE_BYTES = 12 * 1024 * 1024;
const MAX_RESPONSE_LINE_BYTES = 3 * 1024 * 1024;
const DEFAULT_IDLE_TIMEOUT_MS = 40_000;

interface NodeProcessLike {
  argv: string[];
  exitCode?: number;
  stdin: {
    setEncoding(enc: string): void;
    on(event: "data", cb: (chunk: string) => void): void;
    on(event: "end" | "close" | "error", cb: () => void): void;
  };
  stdout: {
    write(chunk: string, cb?: () => void): boolean;
    end(cb?: () => void): void;
  };
  stderr: {
    write(chunk: string): boolean;
  };
  exit(code?: number): never;
}

const proc = (globalThis as unknown as { process: NodeProcessLike }).process;

// 1. Keep stdout 100% dedicated to NDJSON: redirect all console output to stderr.
const writeStderr = (...args: unknown[]) => {
  try {
    const text = args
      .map((a) => (typeof a === "string" ? a : String(a)))
      .join(" ")
      .slice(0, 512);
    proc.stderr.write(`[defuddle-worker] ${text}\n`);
  } catch {
    // ignore stderr write failures
  }
};
console.log = writeStderr;
console.info = writeStderr;
console.warn = writeStderr;
console.debug = writeStderr;
console.error = writeStderr;

// 2. Application-level offline guard: disable global fetch immediately.
Object.defineProperty(globalThis, "fetch", {
  value: async () => {
    throw new Error("Network access is disabled in Kuu offline Defuddle worker");
  },
  writable: false,
  configurable: false,
});

function parseIdleTimeoutMs(argv: string[]): number {
  for (const arg of argv) {
    if (arg.startsWith("--idle-ms=")) {
      const n = Number(arg.slice("--idle-ms=".length));
      if (Number.isFinite(n) && n >= 100 && n <= 600_000) {
        return Math.floor(n);
      }
    }
  }
  return DEFAULT_IDLE_TIMEOUT_MS;
}

const idleTimeoutMs = parseIdleTimeoutMs(proc.argv);
let idleTimer: ReturnType<typeof setTimeout> | null = null;
let exiting = false;

function gracefulExit(code: number) {
  if (exiting) return;
  exiting = true;
  if (idleTimer !== null) {
    clearTimeout(idleTimer);
    idleTimer = null;
  }
  proc.exitCode = code;
  // Drain stdout cleanly before terminating so large final NDJSON responses are never truncated (P2-7).
  try {
    proc.stdout.end(() => {
      proc.exit(code);
    });
  } catch {
    proc.exit(code);
  }
}

function resetIdleTimer() {
  if (exiting) return;
  if (idleTimer !== null) {
    clearTimeout(idleTimer);
  }
  idleTimer = setTimeout(() => {
    gracefulExit(0);
  }, idleTimeoutMs);
}

interface WorkerRequest {
  id: number;
  url: string;
  html: string;
  slotPrefix: string;
}

interface WorkerResponse {
  id: number;
  ok: boolean;
  markdown: string;
  imageUrls: string[];
  slots?: import("./markdown.js").ImageSlot[];
  error?: string;
}

function sendResponse(resp: WorkerResponse) {
  let line = `${JSON.stringify(resp)}\n`;
  if (utf8ByteLength(line) > MAX_RESPONSE_LINE_BYTES) {
    const fallback: WorkerResponse = {
      id: resp.id,
      ok: false,
      markdown: "",
      imageUrls: [],
      error: "response_too_large",
    };
    line = `${JSON.stringify(fallback)}\n`;
  }
  proc.stdout.write(line);
}

function handleLine(line: string) {
  resetIdleTimer();
  const trimmed = line.trim();
  if (!trimmed) return;

  let req: WorkerRequest;
  try {
    req = JSON.parse(trimmed) as WorkerRequest;
  } catch {
    sendResponse({
      id: -1,
      ok: false,
      markdown: "",
      imageUrls: [],
      error: "invalid_json",
    });
    return;
  }

  const id = typeof req.id === "number" && Number.isSafeInteger(req.id) ? req.id : -1;
  if (
    typeof req.url !== "string" ||
    typeof req.html !== "string" ||
    typeof req.slotPrefix !== "string" ||
    !/^KUU[0-9a-f]{32}X$/.test(req.slotPrefix)
  ) {
    sendResponse({
      id,
      ok: false,
      markdown: "",
      imageUrls: [],
      error: "invalid_payload",
    });
    return;
  }

  if (utf8ByteLength(req.html) > MAX_INPUT_HTML_BYTES) {
    sendResponse({
      id,
      ok: false,
      markdown: "",
      imageUrls: [],
      error: "html_too_large",
    });
    return;
  }

  try {
    const extracted = extractFullTextFromHtml(req.html, req.url, {
      rssFullText: true,
      slotPrefix: req.slotPrefix,
      allowMetadataCover: false,
    });
    if (!extracted.ok) {
      sendResponse({
        id,
        ok: false,
        markdown: "",
        imageUrls: [],
        error: extracted.reason || "extraction_rejected",
      });
      return;
    }
    // Reject oversized output intact so Rust can fall back without splitting image tokens.
    if (utf8ByteLength(extracted.markdown) > MAX_MARKDOWN_BYTES) {
      sendResponse({ id, ok: false, markdown: "", imageUrls: [], error: "markdown_too_large" });
      return;
    }
    sendResponse({
      id,
      ok: true,
      markdown: extracted.markdown,
      imageUrls: extracted.imageUrls,
      slots: extracted.slots,
    });
  } catch (err) {
    sendResponse({
      id,
      ok: false,
      markdown: "",
      imageUrls: [],
      error: err instanceof Error ? err.message.slice(0, 200) : "worker_exception",
    });
  }
}

let buffer = "";
let bufferBytes = 0;
let droppingOversizedLine = false;

resetIdleTimer();
proc.stdin.setEncoding("utf8");

proc.stdin.on("data", (chunk: string) => {
  resetIdleTimer();
  let start = 0;

  while (start < chunk.length) {
    const nlIndex = chunk.indexOf("\n", start);
    if (nlIndex === -1) {
      const piece = chunk.slice(start);
      if (!droppingOversizedLine) {
        const pieceBytes = utf8ByteLength(piece);
        if (bufferBytes + pieceBytes > MAX_INPUT_LINE_BYTES) {
          droppingOversizedLine = true;
          buffer = "";
          bufferBytes = 0;
        } else {
          buffer += piece;
          bufferBytes += pieceBytes;
        }
      }
      break;
    }

    const piece = chunk.slice(start, nlIndex);
    start = nlIndex + 1;

    if (droppingOversizedLine) {
      droppingOversizedLine = false;
      buffer = "";
      bufferBytes = 0;
      sendResponse({
        id: -1,
        ok: false,
        markdown: "",
        imageUrls: [],
        error: "input_line_too_large",
      });
      continue;
    }

    const pieceBytes = utf8ByteLength(piece);
    if (bufferBytes + pieceBytes > MAX_INPUT_LINE_BYTES) {
      buffer = "";
      bufferBytes = 0;
      sendResponse({
        id: -1,
        ok: false,
        markdown: "",
        imageUrls: [],
        error: "input_line_too_large",
      });
      continue;
    }

    const fullLine = buffer + piece;
    buffer = "";
    bufferBytes = 0;
    handleLine(fullLine);
  }
});

proc.stdin.on("end", () => {
  if (!droppingOversizedLine && buffer.trim().length > 0) {
    handleLine(buffer);
    buffer = "";
    bufferBytes = 0;
  }
  gracefulExit(0);
});

proc.stdin.on("close", () => {
  gracefulExit(0);
});

proc.stdin.on("error", () => {
  gracefulExit(1);
});
