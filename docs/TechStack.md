# TauriTavern 技术栈

本文档说明 TauriTavern 当前采用的主要技术、架构约束和工程守护。它不是完整依赖清单；精确版本以 `package.json`、`src-tauri/Cargo.toml` 和各 crate 的 `Cargo.toml` 为准。

## 1. 项目定位

TauriTavern 是基于 Tauri v2、Rust 后端与原生 React 19 Shell 构建的跨平台本地 AI 角色扮演与对话工作站，已完成 Phase 0–4 去酒馆化重构（详见 `docs/DeTavernArchitecture.md`）。

核心取舍：

- **资产兼容、壳子退场**：通过 `tt-adapter-storage-core` 与 `tt-adapter-storage-userdata` 外层编解码边界无损导入/导出 SillyTavern 社区角色卡、世界书、预设与聊天 JSONL，并原生承接提示词模板（Async EJS）、楼层交互卡片沙箱与后台脚本（TavernHelper）生态。
- **Clean Architecture 后端**：后端采用 Rust workspace crate 拆分，外层协议与格式严格隔离，依赖方向由边界脚本守卫。
- **强类型直连 IPC**：Native React 19 Shell 通过 `src/tauri-bridge.js` 与 typed `NativeShellClient` 直接调用 Rust commands，不再依赖假 HTTP `/api/*` 拦截层或 jQuery 前端生态。
- **隔离沙箱与一等工作区**：楼层卡片与后台脚本运行在无 `allow-same-origin` 的隔离 iframe 中，经 `MessagePort` + 本地同步镜像与宿主通信；Agent、In-App Assistant 与 MCP 作为一等工作区直接通过强类型 `shellCommandBus` 协同。

## 2. 基础运行栈

| 技术 | 当前用途 |
| --- | --- |
| Tauri v2 | 原生应用 shell、WebView、插件、跨平台打包、移动端入口 |
| Rust stable / edition 2024 | Rust 后端、workspace crate、native integration |
| Cargo workspace | 后端 crate 边界、依赖方向、focused tests |
| Node.js `>=22.13.0` | 前端工具链与 guard scripts |
| pnpm | JavaScript 包管理与项目脚本 |
| Rspack | 前端共享 React 运行时（`lib.react`）与 Native React 19 Shell 双产物构建 |
| TypeScript | 保留宿主 JS（`tsconfig.host.json`）与 Native React 19 Shell（`tsconfig.ui.json`）的严格类型检查 |

## 3. 后端架构

后端以 Clean Architecture 为主轴：越靠近领域语义的代码越靠内，越依赖框架、文件系统、网络、平台 API 的代码越靠外，源码依赖只能从外层指向内层。

当前主要 crate：

| crate | 职责 |
| --- | --- |
| `tauritavern` | Tauri host、commands、composition root、host-bound infrastructure、platform glue |
| `tt-domain` | 领域模型、值对象、领域错误、纯规则 |
| `tt-contracts` | 跨 crate DTO、事件、payload、host resource 契约 |
| `tt-ports` | repository / gateway / runtime trait |
| `tt-application` | use case、service、job coordinator、policy 编排 |
| `tt-adapter-http` | 共享 HTTP client pool/profile/helper |
| `tt-adapter-external-import` | 导入下载与内容站点的地址和响应格式 |
| `tt-adapter-mcp` | RMCP Streamable HTTP discovery、协议版本策略、分页与 schema validation |
| `tt-adapter-provider-http` | LLM、SD、Translate、TTS、provider metadata 的 HTTP repository |
| `tt-adapter-tokenization` | tokenizer concrete repository |
| `tt-adapter-storage-core` | `DataDirectory`、SQLite WAL + FTS5 主存储引擎（`data_root/_tauritavern/library.db`）、核心结构化 SQLite 仓储与薄 JSONL 导入导出编解码器 |
| `tt-adapter-storage-userdata` | 基于 `SqliteLibrary` 的 character 元数据索引、单条目世界书（FTS5）、Agent 记录与物理 PNG/立绘/Skill/工作区文件树 |
| `tt-adapter-media` | avatar/background/user media/image metadata、browser-visible host resource file store |
| `tt-adapter-extension` | third-party extension 发现、安装、版本检查、更新、分支查询/切换、删除与移动；Gitoxide smart HTTP 与 embedded worktree |
| `tt-adapter-quickjs` | 共享 QuickJS 沙箱边界（堆/栈上限、中断池与异常格式化） |
| `tt-adapter-prompt-template` | 原生 ST-Prompt-Template 兼容 EJS 模板编译器与 QuickJS 求值器 |
| `tt-adapter-workspace-shell` | Bashkit（含 jq/Python）与受限工作区 JS 执行 |
| `tt-adapter-triviumdb` / `tt-adapter-vector` | 本地 TriviumDB 多命名空间库与 `redb`/Candle 向量索引 |
| `tt-adapter-sync` | LAN Sync、TT-Sync v2 runtime、client/server、sync jobs |
| `tt-adapter-archive` | data archive import/export executor、archive path safety |

详细边界以 `docs/BackendStructure.md` 为准。

## 4. Rust 依赖分组

| 依赖 | 主要用途 |
| --- | --- |
| `tauri` / Tauri plugins | host shell、文件/通知/打开器/对话框/window state/barcode scanner 等平台能力 |
| `serde` / `serde_json` / `serde_yaml` | DTO、配置、SillyTavern 兼容数据格式 |
| `tokio` / `tokio-util` | 异步任务、文件 IO、取消与运行时能力 |
| `reqwest` / `tokio-tungstenite` / `jsonwebtoken` | provider HTTP/stream/WebSocket、Service Account JWT 签名 |
| `rmcp` / `jsonschema` | MCP lifecycle/protocol 与离线 JSON Schema 2020-12 校验 |
| `gix` / `gix-transport` | third-party extension Git smart HTTP、embedded repository/worktree |
| `tracing` / `tracing-subscriber` / `tracing-appender` | 后端日志、过滤、rolling file、Dev observability |
| `thiserror` | 分层错误类型 |
| `async-trait` | repository / gateway async trait |
| `miktik` | token 估算（计数一律用估算）与精确编解码；分词器编译产物缓存在 `_cache/tokenizers` |
| `image` / `mime_guess` | 角色卡、媒体、图片 metadata |
| `zip` / `tar` / `flate2` / `async-compression` | skill、archive、Dev bundle、压缩数据处理 |
| `axum` / `axum-server` / `ttsync-*` | LAN Sync / TT-Sync v2 |
| `uuid` / `chrono` / `rand` | 标识、时间、随机值 |

当前结构化主存储为 SQLite v8 WAL + FTS5（`data_root/_tauritavern/library.db`）；角色卡由 SQLite `characters` 承接索引与读/查/导出，同时保留 `default-user/characters/*.png` 磁盘元数据一致性以维持 TT-Sync v2（`ttsync-fs`）兼容（纯 Blob Asset 头像解耦归属 Post-Phase-4 `ttsync` v3 里程碑），媒体资产、Skill 包与 Agent 工作区保留独立文件存储；完整存储边界见 `docs/BackendStructure.md`。

## 5. 前端技术栈

Phase 4 切壳后，前端统一为单一 **Native React 19 + Strict TypeScript SPA**（入口 `src/index.html` → `src/scripts/tauri/ui/native-shell/index.tsx`），生产 npm 依赖精简至仅 3 项：

| 技术 | 用途 |
| --- | --- |
| React 19 / React DOM（启用 React Compiler） | Native Shell 唯一表示层、工作区与楼层沙箱承载 |
| `@tanstack/virtual-core` | 长对话虚拟滚动与按需楼层挂载 |
| strict TypeScript / TSX | Native Shell UI、强类型 IPC 客户端、Store、Command Bus 与组件测试 |
| Rspack（双目标构建） | 产出 `src/dist/lib.react.bundle.js` 与 `src/scripts/tauri/ui/native-shell/dist/native-shell.bundle.{js,css}` |

保留的精简宿主 JS 运行时位于 `src/tauri-bridge.js` 与 `src/tauri/main/`：

- `src/tauri-bridge.js`：唯一合法触碰 `window.__TAURI__` 的桥接层。
- `src/tauri/main/services/tavern-helper/`：楼层隔离沙箱 `MessagePort` 控制器、同步镜像、离线库（`_`/`YAML`/`zod`/`$`/`DOMPurify`）与无头 `Scoped Script Runtime`。
- `src/tauri/main/api/`：`agent-tools.js` 与 `tavern-helper*.js` 宿主工具与 RPC 适配。
- `src/tauri/main/services/ai/` 与 `src/tauri/main/kernel/`：流式生成、错误格式化、取消与基础工具。

## 6. 前后端通信

Native Shell 与 Rust 后端的主链路：

```text
Native React 19 Shell (src/scripts/tauri/ui/native-shell/*)
  -> NativeShellClient / shellCommandBus
  -> src/tauri-bridge.js (invoke / listen / Channel)
  -> tauritavern presentation command
  -> tt-application service
  -> tt-ports trait
  -> tt-adapter-* concrete implementation
```

隔离沙箱卡片与后台脚本通信链路：

```text
Isolated Sandbox Iframe (sandbox="allow-scripts", no allow-same-origin)
  <-- MessagePort + Local Sync Mirror -->
  src/tauri/main/services/tavern-helper/sandbox-host-controller.js
  -> src/tauri/main/api/tavern-helper.js
  -> src/tauri-bridge.js -> Rust TavernHelperService
```

维护原则：

- 所有前端与 Rust 通信通过 `src/tauri-bridge.js` 的强类型命令与流通道完成，不再维护假 `/api/*` HTTP 路由拦截。
- 楼层卡片与后台脚本严禁获得同源权限或直接访问宿主 DOM / Tauri IPC。
- 浏览器子资源使用真实 URL/Response 语义，不用 IPC/base64 伪装资源加载。

## 7. 数据与兼容性

TauriTavern 以 SQLite（`data_root/_tauritavern/library.db`）+ 不可变 DAG 分支状态树作为聊天、变量、世界书（含边表）、预设与脚本的唯一权威真源，同时在导入/导出边界保持与 SillyTavern 社区资产的高度兼容：

- 角色卡 PNG v1/v2/v3 / JSON（含内嵌世界书、正则与 `tavern_helper` 脚本/变量；运行态由 SQLite `characters` 承接索引与读/查/导出，保留磁盘 PNG 元数据一致性以兼容 TT-Sync v2，直至 Post-Phase-4 `ttsync` v3 落地纯 Blob Asset 解耦）。
- 世界书 Lorebook JSON、OpenAI Chat Completion 预设 JSON 与聊天 JSONL 导入导出。
- 社区三件套契约：`ST-Prompt-Template` Async EJS、`JS-Slash-Runner` 楼层交互卡片与后台脚本/MVU 变量体系。

数据目录选择与当前状态见 `docs/CurrentState/DataDirectorySelection.md`。

## 8. 工程守护

常用入口：

```bash
pnpm run check
pnpm test
pnpm run check:frontend
pnpm run check:types
pnpm run check:lint
pnpm run test:contracts
pnpm run test:dom
pnpm run check:rust-boundaries
pnpm run test:rust
pnpm run check:rust:dev
```

架构相关 guard：

- `scripts/check-rust-crate-boundaries.mjs` 守住 Rust crate 依赖方向。
- `scripts/check-frontend-guardrails.mjs` 守住保留宿主 JS 的 500 行上限、层级依赖与 `__TAURI__` 单一桥接边界。
- `scripts/check-first-party-ui-guardrails.mjs` 守住 `src/scripts/tauri/ui` 的 React + strict TS/TSX 边界。
- `scripts/check-css-guardrails.mjs` 守住样式表选择器性能规则。
- `scripts/check-platform-identity.mjs` 守住跨平台宿主身份与 Rust `HostPlatform`/`HostKind` 契约。
- `scripts/check-logging-boundaries.mjs` 守住 logging target 使用边界。
- `tsconfig.host.json` 为保留的宿主 JS 与 `src/types.d.ts` 提供 TypeScript 检查。
- `tsconfig.ui.json` 与 `eslint.config.js` 为 `src/scripts/tauri/ui/**/*.{ts,tsx}` 提供 strict TS/TSX 与 lint 检查。

依赖安全审计：

- `pnpm run check:advisories`（`scripts/check-dependency-advisories.mjs`）用 RustSec 审计 `src-tauri/Cargo.lock`，用 npm 公告库审计随应用发布的前端生产依赖（`react`、`react-dom`、`@tanstack/virtual-core`）。本地需先 `cargo install cargo-audit --locked`；前端审计固定使用 npm 官方源，因为镜像源通常不提供审计接口。
- 审计依赖外部公告库，结果会随时间变化，因此不放进 `pnpm run check`。`.github/workflows/dependency-advisories.yml` 每周四审计 dev：Rust 依赖自动升到兼容的修复版本，其余问题写进同一个提醒 PR；dev 没有已知公告时关闭该 PR。
- 确认无法触及的公告写明成立条件：Rust 写进 `src-tauri/.cargo/audit.toml`，前端可在需要时写进 `pnpm-workspace.yaml` 的 `auditConfig.ignoreGhsas`。

## 9. 平台与分发

桌面：

- Windows：MSI / EXE / portable
- macOS：DMG / App Bundle
- Linux：AppImage / DEB / RPM，以及从源码构建的 Nix flake

移动端：

- Android：Tauri Android 工程与原生内容视口，见 `docs/AndroidDevelopment.md`
- iOS：WKWebView 内容视口、policy 与 native glue，见 `docs/iOSDevelopment.md`

便携模式通过 `TAURITAVERN_RUNTIME_MODE=portable` 或 `portable.flag` 启用。

## 10. 相关文档

| 主题 | 文档 |
| --- | --- |
| 后端 Clean Architecture 与 crate 边界 | `docs/BackendStructure.md` |
| 前端集成结构 | `docs/FrontendGuide.md` |
| Host ABI / 请求拦截 / 资源契约 | `docs/FrontendHostContract.md` |
| 当前实现状态 | `docs/CurrentState/README.md` |
| First-party UI 工程基线 | `docs/CurrentState/FirstPartyUI.md` |
| Linux 分发与 Nix | `docs/CurrentState/LinuxRepository.md` |
| 扩展 API | `docs/API/README.md` |
| Agent 架构 | [Agent](Agent/README.md) |
