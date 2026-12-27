# Kuu — Architecture Specification

> Local-first macOS personal reading workbench: Web Clipper + RSS/RSSHub + Typora-grade paper reader + Independent Highlights + Obsidian B1 Vault Sync.

## 1. Core Architectural Decisions (Locked)

| Layer | Choice | Rationale |
|---|---|---|
| **Desktop Shell** | **Tauri 2** (Rust + macOS native WKWebView) | Lowest idle RAM/battery footprint on 16GB fanless M2 Air alongside Edge, Obsidian, PicGo, and Alma; native `rusqlite` bundled C SQLite3 + FTS5; no GC jitter. |
| **Frontend** | React 19 + TypeScript + Vite | Thin `PlatformAdapter` abstracts IPC/FS so the reader UI stays portable if an Electron fallback were ever needed. |
| **Database** | SQLite 3 (WAL mode) + FTS5 + `jieba-rs` | Dedicated single-writer thread (zero `SQLITE_BUSY` lock contention) + read-only connection pool on `spawn_blocking`. Unified `jieba-rs` tokenizer on both write & query paths + parameterized fallback for `<3`-char CJK substring search. |
| **Media Pipeline** | Local cache + downscaled previews + `kuu-media://` protocol | Images downloaded with strict SSRF private-IP block, 5 MiB cap, magic-byte validation, and EXIF/metadata stripping; served over custom protocol (never JSON/Base64 IPC). |
| **Reader Surface** | Typora-grade Markdown + Same-Scroll-Container Margin Notes + `CSS.highlights` | Prose & margin notes share one scroll container (0ms JS work during scroll); cross-node highlights rendered via `CSS.highlights` (zero DOM mutation) with `paragraph -> highlightIds` index for O(k) click hit-testing. |
| **Web Clipper** | Edge/Chrome MV3 Extension (`@kuu/extractor` + `Defuddle`) | Runs directly on live rendered tab DOM (inherits logins); site pre-processors normalize WeChat (`data-src`), Zhihu, Jike; pushes to `http://127.0.0.1:24781` with shared `X-Kuu-Token`. |
| **Obsidian Sync (Phase 2)** | **B1 Dual-File** (`Clippings/` + `Highlights/` with `[[wikilinks]]` + anchor incremental update) + **PicGo HTTP API** (`127.0.0.1:36677/upload`) | Images stay local-only in Inbox/RSS buffer; uploaded via PicGo only on Obsidian export with SHA-256 deduplication (`image_uploads` cache), avoiding cloud pollution and Obsidian plugin double-upload. |

## 2. Monorepo Layout

```text
kuu/
├── docs/ARCHITECTURE.md
├── packages/
│   ├── shared/         # Shared TS models, URL canonicalizer, PlatformAdapter contract
│   └── extractor/      # Defuddle wrapper, WeChat/Zhihu/Jike pre-processors, Turndown Markdown
└── apps/
    ├── desktop/        # Tauri 2 (src-tauri/ Rust backend + src/ React frontend)
    └── extension/      # Edge/Chrome MV3 Web Clipper ("Kuu Clipper")
```

## 3. Security & Reliability Guardrails

- **Local Ingest Server (`127.0.0.1:24781`)**: Loopback bind only, 32-byte random `X-Kuu-Token` (file mode `0600`, constant-time compare), strict extension/localhost CORS allowlist, 10 MiB body limit, strict `http`/`https` URL validation.
- **Image Ingestion**: DNS/IP SSRF guard rejecting loopback/private/link-local/ULA ranges (including redirects), 5 MiB size limit per image, format verification via header bytes, metadata/EXIF stripped when writing preview & normalized copies.
- **XSS Prevention**: All rendered article HTML passes through strict `DOMPurify` allowlist before mounting; custom `kuu-media://` validates exact 64-char lowercase hex SHA-256 (zero path traversal).

## 4. Week 1 Performance Acceptance Bar (M2 Air / 16GB)

- Cold start to interactive: `<= 1.0s`
- Menu-bar hot wake P95: `<= 100ms`
- Long article stress (`50,000` chars + `100` highlights + `30` images): smooth 60fps scrolling, frame work kept under budget
- Highlight click hit-test P95: `<= 8ms`
- Virtualized list (`5,000` articles / `5,000` highlights): zero white-flash jank
- Local FTS5 search P95 (Chinese + English): `<= 100ms`
- Background write burst (`100` concurrent feed articles): foreground scrolling & selection remain responsive
