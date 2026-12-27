# Kuu

**Kuu** 是一款面向 macOS 的**本地优先个人阅读、RSS 订阅与网页剪存工作台**，基于 **Tauri 2（Rust + WKWebView + React/TypeScript + SQLite FTS5）** 与 **Chrome / Edge MV3 浏览器剪存扩展**构建。

> 把喧嚣的信息流挡在门外，只为真正值得停留的文字留出一张安静、克制、本地持久化的书桌。

---

## 一、面向的使用场景

1. **订阅聚合与摘要源自动抓全文**
   - 导入 Inoreader / 标准 OPML 订阅源，在本地按订阅源独立间隔定时抓取 RSS / Atom / JSON Feed。
   - 针对仅输出简介的摘要型博客（如独立技术博客、个人周刊等），自动识别并调用按需唤醒的本地 **Defuddle Worker** 抓取干净全文，告别反复跳回网页读残缺摘要。
   - 适配低频打开习惯（一两天或每周打开几次）：挂在菜单栏时平时 **0 额外 Node 进程常驻**，需要抽取时按需拉起，空闲 30 秒自动退出释放内存。

2. **浏览器一键剪存（深度适配中文内容站点）**
   - 通过配套的 Edge / Chrome 扩展 **Kuu Clipper**，在已登录的浏览器标签页直接抽取当前渲染好的文章正文，推送至本机回环接口（`127.0.0.1:24781`）入库暂存箱。
   - 内置微信公众号（`data-src` 高清图与 HTTPS 升级、扫码/打赏块清理）、知乎（外链重定向无损解包、原图与公式保留）、即刻等站点预处理器。

3. **无干扰类纸张精读与知识沉淀**
   - 面向深度精读：Typora 风格干净文档流排版，提供暖米纸 / 羊皮纸 / 墨夜主题与专注模式，减少多余弹窗与视觉噪音。
   - 原文严格保持不可变，保护高亮锚点永不漂移；划词高亮与批注在独立「高亮与笔记」模块集中检索、筛选与复盘，并预留与 Obsidian / PicGo 的导出协同能力。

---

## 二、核心功能特点

### 1. 精读与排版体验
- **类纸张阅读引擎**：支持字号、行高、页宽、字体与主题微调，支持 `KaTeX` 行内/块级数学公式、`highlight.js` 代码块语法高亮（含动态多反引号围栏保护）与图片灯箱。
- **零 DOM 侵入划词高亮**：基于浏览器原生 `CSS.highlights` API 实现跨节点连续高亮；单篇文章内高亮区间互斥（避免叠色浑浊），再次选中已有高亮直接切为改色 / 编辑批注 / 删除。
- **侧边批注与独立高亮库**：批注与正文同滚动容器对齐显示，支持独立「高亮与笔记」视图按颜色/全文检索与一键回跳原段落。
- **按需展开的文档大纲**：顶栏点击「大纲」展开，支持点击外部区域、`Esc`、跳转标题或切换文章时自动收起，不遮挡阅读视线。

### 2. RSS 订阅与按需 Defuddle 全文抽取
- **完整订阅管理**：支持自动发现网页 Feed 链接、OPML 1.0/2.0 导入导出、按文件夹分组、单源/全量刷新、指数退避与 ETag / 304 增量校验。
- **按需唤醒的离线 Defuddle Worker**：
  - 桌面端与浏览器扩展共用 `@kuu/extractor`（`defuddle@0.19.13` + 共享中文站点预处理 + 增强 Turndown Markdown 转换器）。
  - 独立单 Worker Actor + 双优先级有界队列（手动阅读优先于后台自动刷新）、单篇 5 秒绝对截止时间、流式响应字节上限、3 次异常自动 60 秒熔断，任何异常自动无感降级回 Rust 本地抽取器。
  - 严格离线执行与双层内容质量闸门：所有网络请求仅在 Rust `SafeHttp` 中执行；拦截 Defuddle 内部错误、整页 `<body>` 导航/页脚回退与纯链接目录页，避免误覆盖已有摘要。

### 3. 本地优先与安全边界
- **极速中英文全文检索**：SQLite WAL 模式 + 独立单写线程 + FTS5 + `jieba-rs` 中文分词（写查统一分词 + 短词回退），虚拟列表流畅承载数千篇文章与高亮。
- **安全本地媒体缓存**：图片下载强制 SSRF 私有/回环 IP 拦截、5 MiB 上限、魔数校验与 EXIF 元数据剥离，通过自定义 `kuu-media://` 协议提供本地预览，不让 WebView 直接访问未缓存外链。
- **安全本地接收服务**：剪存服务仅监听 `127.0.0.1`，32 字节随机 `X-Kuu-Token` 常量时间鉴权、严格 Origin 白名单与外链跳转校验。

---

## 三、目录结构

```text
kuu/
├── docs/
│   └── ARCHITECTURE.md          # 架构设计与安全/性能指标说明
├── packages/
│   ├── shared/                  # 共享 TS 类型、URL 规范化与阅读统计
│   └── extractor/               # Defuddle 适配、中文站点预处理、Turndown 与离线 Worker 打包
└── apps/
    ├── desktop/                 # Tauri 2 桌面应用（src-tauri/ Rust 后端 + src/ React 前端）
    └── extension/               # Chrome / Edge MV3 浏览器剪存扩展（Kuu Clipper）
```

---

## 四、快速开始

### 环境要求
- macOS（Apple Silicon / Intel）
- Node.js >= 18
- Rust toolchain（`cargo` / `rustc`）

### 1. 安装依赖与开发运行
```bash
npm install
npm run tauri:dev
```

### 2. 构建 macOS Release 应用（`.app`）
```bash
npm run build
npm -w @kuu/desktop run tauri:build -- --bundles app
```
构建产物位于 `apps/desktop/src-tauri/target/release/bundle/macos/Kuu.app`（已自动将自包含 `defuddle-worker.cjs` 打包至 `Contents/Resources/defuddle-worker.cjs`）。

### 3. 加载 Edge / Chrome 剪存扩展（Kuu Clipper）
1. 构建扩展：
   ```bash
   npm run build:extension
   ```
2. 在 Edge / Chrome 中打开扩展管理页（`edge://extensions/` 或 `chrome://extensions/`），开启 **开发者模式**。
3. 点击 **加载解压缩的扩展**，选择本地仓库下的 `apps/extension/dist` 目录。
4. 在 **Kuu → 设置** 中复制 `X-Kuu-Token`，填入扩展设置即可一键剪存。

### 4. 全量校验与测试
```bash
# 包构建 + Worker 离线审计 + 4/4 TS 类型检查 + Vitest 单测 + Vite/扩展构建 + Rust 单测
npm run check:all

# Rust Clippy 零警告检查
cargo clippy --manifest-path apps/desktop/src-tauri/Cargo.toml --all-targets -- -D warnings

# 真实打包 Defuddle CJS Worker 端到端集成测试（需本机安装 Node >= 18）
cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml real_bundled_defuddle_worker -- --ignored --nocapture
```

---

## 五、开源引用与致谢（Acknowledgements）

Kuu 的实现离不开以下优秀开源项目与社区工具的坚实基础，在此向所有作者与维护者致以诚挚感谢：

### 核心内容抽取与解析
- **[Defuddle](https://github.com/kepano/defuddle)**（by [@kepano](https://github.com/kepano)，MIT License）— Kuu 浏览器剪存与桌面端按需全文抽取的核心网页正文识别与标准化引擎。
- **[linkedom](https://github.com/WebReflection/linkedom)**（ISC License）— 支撑离线 Node Worker 的轻量高速 DOM 实现。
- **[Turndown](https://github.com/mixmark-io/turndown)**（MIT License）— HTML 到干净 Markdown 的转换引擎。
- **[esbuild](https://github.com/evanw/esbuild)**（MIT License）— 将 Defuddle Worker 打包为零 `node_modules` 依赖的自包含脚本。

### 桌面端框架与 Rust 生态
- **[Tauri](https://github.com/tauri-apps/tauri)**（MIT / Apache-2.0）— 轻量、原生体验的 macOS 桌面应用框架。
- **[SQLite](https://www.sqlite.org/)** & **[rusqlite](https://github.com/rusqlite/rusqlite)** — 本地持久存储与 FTS5 全文检索。
- **[jieba-rs](https://github.com/messense/jieba-rs)** — 中文分词支持。
- **[feed-rs](https://github.com/feed-rs/feed-rs)**、**[quick-xml](https://github.com/tafia/quick-xml)**、**[scraper](https://github.com/rust-lang/scraper)**、**[encoding_rs](https://github.com/hsivonen/encoding_rs)** — RSS / Atom / JSON Feed、OPML 与 HTML 解析及编码识别。
- **[tokio](https://github.com/tokio-rs/tokio)**、**[axum](https://github.com/tokio-rs/axum)**、**[reqwest](https://github.com/seanmonstar/reqwest)**、**[image](https://github.com/image-rs/image)** — 异步运行时、本地剪存 HTTP 服务、安全网络抓取与本地图片压缩/EXIF 剥离。

### 前端渲染与交互
- **[React](https://github.com/facebook/react)** & **[Vite](https://github.com/vitejs/vite)** — 前端界面与构建工具。
- **[markdown-it](https://github.com/markdown-it/markdown-it)**、**[KaTeX](https://github.com/KaTeX/KaTeX)**、**[highlight.js](https://github.com/highlightjs/highlight.js)**、**[DOMPurify](https://github.com/cure53/DOMPurify)** — Markdown 渲染、数学公式、代码高亮与安全清洗。
- **[TanStack Virtual](https://github.com/TanStack/virtual)** & **[Lucide](https://github.com/lucide-icons/lucide)** — 长列表虚拟化与图标库。

### 产品设计灵感参考
感谢 **Obsidian Web Clipper**、**Typora**、**Inoreader**、**RSSHub**、**邸报（Dibao）**、**新枝** 与 **Cubox** 在内容剪存、订阅聚合与安静阅读体验上的产品启发。

---

## 六、本次推送核心内容（2026-12-27）

- **Phase 1 · 本地精读工作台与浏览器剪存底座**：Tauri 2 + SQLite WAL/FTS5/`jieba-rs` + `kuu-media://` 本地安全媒体缓存 + 三栏类纸张阅读器 + `CSS.highlights` 互斥划词高亮与批注 + 独立「高亮与笔记」模块 + Chrome/Edge MV3 `Kuu Clipper` 扩展。
- **Phase 3 · RSS 订阅与图文缓存系统**：RSS/Atom/JSON Feed 解析与自动发现、OPML 导入导出、摘要源自动识别与游标回填、双优先级本地图片队列与暂停/退订权限隔离。
- **Defuddle 按需离线 Worker 接入**：桌面端全文抽取统一接入 `@kuu/extractor`（`defuddle@0.19.13` + 中文站点预处理 + 占位符同源图片收集 + 动态代码围栏 + 表格与响应硬预算 + 30s 空闲回收与异常自动降级 Rust）。
- **阅读体验细节打磨**：系统浏览器外链跳转、行内代码零空白断层高亮、互斥防重叠高亮、动态围栏防 KaTeX 误渲染、移除左边缘悬停热区改为点击式大纲交互。
