# TauriTavern 去酒馆化与原生三件套架构设计方案

本文档为 TauriTavern 第二轮架构重构的权威设计规范（Spec），确立“**资产兼容、壳子退场**”的长期演进方向，并定义原生三件套（提示词模板 EJS、楼层交互卡片沙箱、后台脚本运行时）、Rust 后端纯化、Native React 19 Shell 与五阶段拆壳路线图。

> **已确认策略**：
> - 推进节奏：按 **Phase 0 → Phase 1 → Phase 2 → Phase 3 → Phase 4** 顺序稳健推进；
> - 第三方工具/生图（含 ComfyUI）：**不依赖也不继续维护内置 `stable-diffusion` 插件**，统一由 MCP Server（如 ComfyUI MCP）或受控本地端点（`UserEndpointAccess`）+ 脚本生态自由对接。

> **架构演进状态（原生 TavernHelper 退役）**：主干保留轻量原生 Rust `PromptTemplateService`（QuickJS 异步 EJS）与内置 `code-render`（`tt-sandbox` 隔离代码块预览）；原生 TavernHelper（`TavernHelperService`）、`ScriptService`、`Scoped Script Runtime` 与内置脚本管理器已退役，用户脚本、MVU 与酒馆助手扩展 API 统一交由第三方 `JS-Slash-Runner` 扩展承载。下文 2.3 节及路线图中相关设计保留作为历史记录。

---

## 1. 架构目标与硬性边界（60/95 原则）

### 1.1 必须保留并做强的 95% 社区核心资产

| 资产 / 能力 | 兼容方式 | 目标承载层 |
| --- | --- | --- |
| 角色卡（PNG v1/v2/v3、JSON、内嵌世界书、正则、`tavern_helper`） | 导入/导出无损转换；运行态由 SQLite 主库承接 | `tt-adapter-st-import` + SQLite |
| 世界书（Lorebook JSON、绿灯/蓝灯/递归/Sticky/Cooldown/InclusionGroup/向量/图） | SQLite 单条目主库 + FTS5/向量/SQLite 边表 + 导入导出 | `WorldInfoEngineService` |
| 预设（OpenAI Preset `prompts[]`、`prompt_order[]`、动态 Marker、正则、脚本） | 迁入 SQLite；编译统一走 Rust `ContextCompiler` | `ContextCompilerService` |
| 聊天记录（JSONL、多 Swipe、分支树） | SQLite + 不可变 DAG 分支状态树；JSONL 仅做导入导出 | `ChatStateService` |
| **原生三件套 ①：提示词模板（`ST-Prompt-Template`）** | Rust QuickJS 原生引擎，0 依赖前端 DOM | `tt-adapter-prompt-template` + `PromptTemplateService` |
| **原生三件套 ②：楼层交互卡片渲染（`JS-Slash-Runner` / 小白X）** | React 19 `<TavernHelperSandboxFrame />` 隔离 iframe + `MessagePort` | `TavernHelperService` + Sandbox Prelude |
| **原生三件套 ③：酒馆助手后台脚本 & 按钮（含 MVU 数值框架）** | `Scoped Script Runtime`（无头隔离 iframe + 原生按钮栏 + SQLite 脚本表） | 新增 `ScriptService` + Host Script Runtime |
| 正则脚本（全局 / 预设 / 角色三级）、快捷回复（QR） | Rust `RegexService` + 原生 React UI 管理 | `tt-application` + Native Shell |
| 外部生态对接（含 ComfyUI 生图、自定义工具/工作流） | 通用 MCP 协议 + 受控本地端点（`UserEndpointAccess`）+ 后台脚本调用 | `McpService` + `ScriptService` |

### 1.2 明确退场的 5% 负资产（不再背负运行态兼容税）

1. **SillyTavern 1.19 前端壳**：`src/index.html`、`src/script.js`、`src/scripts/openai.js`、`world-info.js`、`slash-commands.js`、jQuery / jQuery UI / Select2 / Handlebars / Moment / Showdown 与 18 个老内置 JS 扩展（含内置 `stable-diffusion` 等）。
2. **假 HTTP `/api/*` 拦截总线与 404 入口构建黑魔法**：241 条注册假路由、`fetch`/`$.ajax` 双拦截、`abortable-response.js`、LCS `fetch-rewrite-observer.js`、404-entry `app-importmap.js`、开发态 Service Worker `tt-ext-sw.js`。
3. **直操主窗口 DOM 的第三方 ST 前端插件**：放弃 `SillyTavern.getContext()` 148 个可变全局对象、`window.parent.$` 逃逸、第三方渲染器/EJS 硬编码互斥礼让、以及 `ensureAllDrawersHydrated()` 抽屉全量水合。
4. **2023 长尾后端**：AI Horde、14 种冷门 TextCompletion（保留现代 OpenAI Compat / Ollama / llama.cpp 等主流后端）、ST Extras Embedding、内置 Stable Diffusion 后端（ComfyUI/WebUI 改由外部 MCP 或受控端点接入）、30+ 社区爬取式 TTS 与冷门翻译接口。

### 1.3 四条架构不变量

1. **单一真源（Single Source of Truth）**：SQLite（`library.db`）+ 不可变 DAG 分支状态树是聊天、变量、世界书、预设、脚本的唯一权威；彻底消除“ST 老对象 ↔ SQLite”双向同步或篡改逆向推测。
2. **严格物理隔离（Zero Same-Origin Escape）**：所有楼层卡片与后台脚本 iframe 严禁 `allow-same-origin`，仅通过一次性 nonce 握手的 `MessagePort` 与宿主通信，永不接触宿主 DOM、Cookie 或 Tauri IPC。
3. **Clean Architecture 方向不变**：继续由 `scripts/check-rust-crate-boundaries.mjs` 物理守卫；外层协议与格式（LLM Wire、ST Import/Export）严格留在 `tt-adapter-*`。
4. **Fail Fast 与可诊断**：不支持的 DOM 越界操作或缺失契约显式报错并展示可读诊断卡片，绝不静默降级。

---

## 2. 原生三件套完整兼容矩阵与关键技术设计

```mermaid
flowchart TB
    subgraph Import["导入与持久化边界"]
        CardPNG["角色卡 PNG / JSON"] --> StImport["tt-adapter-st-import"]
        PresetFile["预设 JSON"] --> StImport
        WorldFile["世界书 JSON"] --> StImport
        StImport --> DB["SQLite v7 主库: chats / chat_state_versions / world_books / world_entries / world_edges / presets / scripts"]
    end

    subgraph RustEngine["Rust 唯一编译与执行核心"]
        DB <--> StateSvc["ChatStateService (6级作用域 + 分支DAG)"]
        DB <--> WorldSvc["WorldInfoEngineService (FTS5 + 向量 + SQLite边表)"]
        DB <--> ScriptSvc["ScriptService (Global / Preset / Character)"]
        StateSvc --> Compiler["ContextCompilerService"]
        WorldSvc --> Compiler
        Compiler <--> QuickJS["tt-adapter-prompt-template (Async QuickJS EJS)"]
        DB <--> THSvc["TavernHelperService (统一 RPC 服务)"]
    end

    subgraph WebView["Native React 19 Shell"]
        THSvc <-- "Typed Tauri IPC" --> HostBus["Host Sandbox Manager"]
        HostBus <-- "MessagePort + Sync Mirror" --> FloorIframe["楼层隔离沙箱 iframe"]
        HostBus <-- "MessagePort + Sync Mirror" --> BgIframe["无头后台脚本沙箱 iframe"]
        HostBus --> ActionBar["原生快捷按钮栏 / Overlay 槽位 / Toast"]
        HostBus --> ChatUI["虚拟化原生聊天流 + Agent / Assistant 一等侧栏"]
    end
```

### 2.1 套件一：提示词模板引擎（原生替代 `ST-Prompt-Template`）

源码落点：`src-tauri/crates/tt-adapter-prompt-template/src/{compiler,evaluator}.rs`、`src-tauri/crates/tt-application/src/services/prompt_template_service.rs`。

| 能力项 | 改造目标 |
| --- | --- |
| EJS 语法与异步求值 | 编译输出从同步 `(function(){...})()` 升级为 `(async function(){...})()`，原生支持 `<%- await getwi(...) -%>` |
| 输出与嵌套求值 | Prelude 注入 `print(...args)` 与 `evalTemplate(tpl, extraData)`（共享同一事务、递归深度上限 `<= 8`） |
| `define(name, value, merge)` | 支持注册 JS 函数并在调用时绑定 `this` 为模板上下文（`this.getvar` / `this.setvar`）；支持 `merge=true` 合并 |
| 变量直接访问与别名 | 暴露 `variables` 对象，补齐 `getLocalVar`、`getMessageVar`、`key === null` 取整树、点路径（lodash `_.get` 语义）与 `noCache` |
| `getwi` / `getWorldInfo` | 省略首参时自动继承当前世界书上下文；支持 `uid` / comment 标题 / `RegExp` 匹配，并递归求值引入条目的 EJS |
| 辅助函数与工具库 | 补齐 `getpreset()`、`getqr()`、`parseJSON()` 与轻量 `_`（`get`/`set`/`unset`/`merge`/`has`/`cloneDeep`/`isEmpty`/`uniq`） |
| `@INJECT` 三模式注入 | 扫描**未启用世界书条目 comment 标题**中的 `@INJECT`：`pos=N,role=...`（含负索引）、`target=user\|assistant\|system,index=N,at=before\|after`、`regex="...",at=before\|after`；严格按 `pos > target > regex`、同位按 `order` 排序并应用条目触发概率 |
| 世界书快捷标签 | 支持条目标题 `[GENERATE:BEFORE]` / `[GENERATE:AFTER]` 快捷位置注入 |
| 全链路收敛 | 群聊、`continue`、`impersonate`、`quiet`、Preview、Agent 统一走 Rust `ContextCompilerService` |

### 2.2 套件二：6 级变量体系与酒馆助手提示词宏

1. **6 级变量作用域**（扩展 `TavernVariableScopeDto` 与 `ChatStateService`）：
   - `global`：SQLite 全局变量
   - `preset`：绑定当前激活预设（Phase 1 暂存于预设文档 `extensions.tavern_helper.variables`，待 Phase 2 `presets` 表落地后迁移至 SQLite `presets.variables_json`）
   - `character`：绑定当前角色卡（由 `extensions.tavern_helper.variables` 初始化）
   - `chat`：绑定当前对话分支状态树（`chat_state_versions.variables_json`）
   - `message`：绑定楼层与激活 Swipe（支持正索引、负深度索引如 `-1`/`-2` 与 `'latest'`，随分支状态树自动隔离与回滚）
   - `script`：绑定脚本实例（`scripts.data_json`，脚本内省略 `script_id` 自动绑定自身）
   - *(可选兼容)* `extension`：按 `extension_id` 映射到 `extension_kv` 表
2. **Rust `MacroEngine`（`tt-domain/src/macro_engine.rs`）内建酒馆助手变量宏**：
   - `{{get_global_variable::path}}` / `{{format_global_variable::path}}`
   - `{{get_preset_variable::path}}` / `{{format_preset_variable::path}}`
   - `{{get_character_variable::path}}` / `{{format_character_variable::path}}`
   - `{{get_chat_variable::path}}` / `{{format_chat_variable::path}}`
   - `{{get_message_variable::path}}` / `{{format_message_variable::path}}` / `{{format_message_variable_quoted::path}}`
   - **语义规则**：点路径寻址（支持数组下标）；递归忽略所有 `$` 开头的元数据键（如 MVU `$meta`）；`get_*` 对裸字符串值直接返回不带引号的原始字符串（对齐 `JS-Slash-Runner >= 3.3.1`），对对象/数组/数值/布尔等非字符串值输出单行 `JSON.stringify`；`format_*` 输出 `YAML.stringify(...).trimEnd()`。

### 2.3 套件三：楼层沙箱与后台脚本运行时（原生替代 `JS-Slash-Runner`）

> **状态说明（已退役）**：本节描述的原生 `TavernHelperService`、`ScriptService`、`Scoped Script Runtime`、同步热镜像与内置脚本管理器均已退役，全局/预设/角色脚本与 MVU 统一改由第三方 `JS-Slash-Runner` 扩展运行；主干仅保留面向内置 `code-render` 的轻量 `tt-sandbox` 隔离代码块预览。

#### 核心机制：Local Sync Mirror（同步热镜像 + 乐观写 + 异步提交）

针对社区酒馆助手 v3/v4 将 `getVariables()`、`replaceVariables()`、`getScriptButtons()`、`getMessageId()` 等定义为**同步调用（无需 `await`）**的事实：

1. 宿主在挂载 iframe 握手与状态变更时，经 `MessagePort` 推送带 `revision` 的热镜像快照（各作用域变量、`scriptButtons`、`scriptMeta`、`messageId`、`lastMessageId`、`chatSummary`）。
2. **同步读**：直接从本地热镜像深拷贝同步返回（不写 `await` 立得结果，写 `await` 在 JS 下同样合法）。
3. **乐观写 + 有序提交**：同步更新本地镜像并返回（异步 `updater` 返回 `Promise`），后台按严格 FIFO 写队列经 `MessagePort` 提交至 Rust `TavernHelperService`；成功后广播新 `revision` 刷新同会话其他沙箱，失败则回滚镜像并触发告警。

#### 酒馆助手完整 API 兼容矩阵

| API 类别 | 兼容接口清单（Sync / Async） | 实现归属 |
| --- | --- | --- |
| **变量（6 级作用域）** | `getVariables` (Sync), `replaceVariables` (Sync), `updateVariablesWith` (Sync/Async), `insertOrAssignVariables` (Sync), `insertVariables` (Sync), `deleteVariable` (Sync) | `sandbox-prelude.js` 同步镜像 + Rust `TavernVariableScopeDto` |
| **世界书（新旧双名映射）** | **新版**：`getWorldbookNames`, `getGlobalWorldbookNames`, `rebindGlobalWorldbooks`, `getCharWorldbookNames`, `rebindCharWorldbooks`, `getChatWorldbookName`, `rebindChatWorldbook`, `getOrCreateChatWorldbook`, `createWorldbook`, `createOrReplaceWorldbook`, `deleteWorldbook`, `getWorldbook`, `replaceWorldbook`, `updateWorldbookWith`, `createWorldbookEntries`, `deleteWorldbookEntries`<br>**旧版别名**：保留 `getLorebook*` / `setLorebookEntries` / `createLorebookEntries` / `deleteLorebookEntries` | Rust `WorldInfoEngineService` 单条目 ACID 仓储 |
| **脚本与按钮** | `getScriptId` (Sync), `getScriptName` (Sync), `getButtonEvent` (Sync), `eventOnButton`, `getScriptButtons` (Sync), `replaceScriptButtons` (Sync), `updateScriptButtonsWith` (Sync/Async), `appendInexistentScriptButtons` (Sync), `getAllEnabledScriptButtons` (Sync), `getScriptTrees`, `replaceScriptTrees` | Rust `ScriptService` + Headless Iframe + React Action Bar |
| **消息与角色** | `getChatMessages`, `setChatMessages`, `createChatMessages`, `deleteChatMessages`, `getLastMessageId` (Sync), `getMessageId` / `getCurrentMessageId` (Sync), `getCharacter`, `updateCharacterWith`, `getCharAvatarPath` | 补齐当前楼层 ID 注入、负索引切片与角色 RPC |
| **预设与正则** | `getPreset`, `replacePreset`, `updatePresetWith`, `getTavernRegexes`, `replaceTavernRegexes`, `updateTavernRegexesWith`, `formatAsTavernRegexedString`, `isCharacterTavernRegexesEnabled` | SQLite 预设与 `RegexService` |
| **生成与斜杠命令** | `generate`, `generateRaw`, `stopGenerationById`, `stopAllGeneration`, `triggerSlash`, `substitudeMacros` / `substituteMacros` | Rust `slash_command.rs` 高频指令 + `ContextCompilerService` |
| **事件总线（双常量表）** | `eventOn`, `eventOnce`, `eventRemoveListener`, `eventEmit`, `eventEmitAndWait`, `eventMakeFirst`, `eventMakeLast`<br>`tavern_events`（原值精确对齐，含 `'message_received'`、`'chat_id_changed'`、`'GENERATION_AFTER_COMMANDS'`、`'characterDeleted'` 等）与 `iframe_events` | Host Event Bus 统一派发 |
| **沙箱内置前端库 & ESM** | 预置离线库：`_` (lodash), `YAML`, `zod`, `$` (jQuery，仅限沙箱内部 DOM), `toastr`（转发宿主 Toast）, `DOMPurify`；注入离线 `<script type="importmap">` 加速常见模块 ESM `import`，受控允许外部 HTTPS 模块 | 兼顾离线/移动端可用性与 MVU/Zod 脚本兼容 |
| **声明式宿主槽位** | `callGenericPopup`（纯文本/确认/输入）、`requestOverlaySlot` / `closeOverlaySlot`（侧栏/浮窗/全屏切换）、基础音频播放代理 | 安全承接全屏状态栏/背包/HUD 需求，零宿主 DOM 逃逸 |

#### `Scoped Script Runtime`（后台脚本运行时）契约

1. **导入/导出格式兼容**：
   - 角色卡解析依次兼容：`data.extensions.tavern_helper`（对象格式 `{ scripts, variables }` 与社区 tuple 数组 `[['scripts', ...]]` via `Object.fromEntries`）以及历史键 `TavernHelper_scripts` / `TavernHelper_characterScriptVariables`。
   - 预设解析同时兼容 `extensions.tavern_helper.variables` 与历史拼写 `variales`。
   - 导出角色卡/预设时严格遵守每个脚本的 `export_with: { data, button }`，为 `false` 时清空运行时私有数据后再导出。
2. **沙箱生命周期与授权安全**：
   - 每个启用脚本运行于独立的 `0×0` 不可见 `<iframe sandbox="allow-scripts">`（严禁 `allow-same-origin`）；自动识别 ESM 语法并以 `<script type="module">` + 离线 importmap 装载。
   - 生命周期按 `global`（启动）→ `preset`（切预设重载）→ `character`（切卡/切聊天重载）自动隔离销毁，零内存泄漏。
   - 外部导入脚本默认 `approved_sha256 = NULL`（未授权不运行），首次打开展示脚本清单供用户确认；源码 SHA-256 变更时重新确认。
3. **越界黑魔法兜底**：
   - 试图通过 `window.parent.$` / `top.document` 魔改主界面 DOM 时，由 `TavernHelperSandboxViolationError` 显式拦截并展示诊断卡片；后续可调用内置 `In-App Agent` 辅助转译为标准声明式沙箱脚本。

---

## 3. Rust 后端纯化与统一存储演进（SQLite v7）

### 3.1 SQLite v7 统一存储收口（四库并存 → SQLite 主库 + 单向量库）

基于 `tt-adapter-storage-core/src/sqlite/schema.rs`（当前 `SCHEMA_VERSION = 6`），`SCHEMA_VERSION = 7` 引入三张核心表：

1. **`scripts` 表**：承载 `global` / `preset` / `character` 三级脚本树、`content_sha256`、`approved_sha256`、`button_enabled`、`buttons_json`、`data_json`、`export_with_json`。
2. **`presets` 表**：迁出宿主的 `file_preset_repository.rs`，承载预设正文、`variables_json`、`regex_scripts_json` 与 `revision`，仅导入/导出时读写物理 `.json`。
3. **`world_edges` 表**：将 `WorldInfoEngineService` 依赖 `TriviumDB` 维护的世界书实体图直接下沉为 SQLite 同事务边表，**彻底消灭跨库不一致、残留入边与内存脏表**；两套 `redb` 向量索引合并为按 `(namespace, model_id, dimension)` 分区的单一向量库。
4. **角色卡 PNG 解耦（Phase 4）**：SQLite `characters` 成为权威真源，头像仅存纯图片 Blob Asset，导出角色卡 PNG 时由 `tt-adapter-st-import` 合成 `chara`/`ccv3` `tEXt` chunk。

### 3.2 同步与分层治理

- **Sync 协议演进分期治理（TT-Sync v2 兼容 → Post-Phase-4 v3 实体增量）**：由于 `ttsync-core` v2（`ManifestV2` / `SyncPath`）是与既有 TT-Sync v2 服务端共享的外部 `crates.io` 协议，Phase 2 交付以 SQLite 为权威真源的投影收敛（含 SQLite v8 `presets` 在模块化 `sqlite_sync_projection/` 中的收口），保持与现有 TT-Sync v2 服务端 100% 协议兼容；原生结构化实体增量同步协议（`ttsync` v3，届时可退役 `sqlite_sync_projection/`）作为 Post-Phase-4 协议演进独立推进。
- **Provider Wire-Format 外移与 IR 收口**：将 `tt-application/src/services/chat_completion_service/payload/`（14,287 行）迁入外层 adapter，用 `tt-contracts::llm_ir::CanonicalMessage` 贯通编译 → 网关 → 供应商。
- **God Service 拆分与命令收敛**：拆分 `context_compiler_service`、`world_info_engine_service`、`tavern_helper_service`；将 `AppServices`（57 字段）按领域分组；合并 4 套重复 `begin/append/finish/abort_*_commit` 分块上传命令。
- **长尾协议配置化与裁剪**：OpenAI 兼容聚合站收敛为数据驱动 `ProviderProfile`；下线 AI Horde、内置 SD 仓储、冷门 TextCompletion、ST Extras Embedding 与冷门 TTS/翻译；外部生图（含 ComfyUI）通过 MCP 或受控本地端点对接。

---

## 4. Native React 19 Shell 架构

将现有 40.9k 行第一方 React 19 + Strict TS 升级为唯一 SPA 应用壳：
- **单一 Rspack 构建**：彻底移除 404-entry importmap、双份源码打包、测试文件误入包、jQuery 生态与 241 条假 HTTP 路由；
- **一等融合工作区**：虚拟化对话主视图 + 分支树导航 + Floor Sandbox Admission + Script Action Bar + 单条目世界书编辑器 + 预设与 EJS 预览 + 脚本管理器 + 扶正为一等侧栏的 `agent-system` / `in-app-agent` / `mcp-manager`；
- **内部 Typed Command 直控**：`in-app-agent` 通过强类型 Store/Command API 操控应用，退役通过截屏与虚拟光标操控自家老 UI 的 `@tauritavern/app-use` RPA 机制。

---

## 5. 五阶段施工路线图与验收门禁

```mermaid
flowchart LR
    P0["Phase 0: 立刻止血与打包瘦身"] --> P1["Phase 1: 原生三件套 95% 社区兼容"]
    P1 --> P2["Phase 2: Rust 后端纯化与 SQLite v7 收敛"]
    P2 --> P3["Phase 3: 并行建设 Native React 19 Shell"]
    P3 --> P4["Phase 4: 切壳清旧与领域模型解绑"]
```

### Phase 0：立刻止血与构建止损
1. **收口 `useNativeChatCompiler` 浪费与僵尸代码**：命中原生编译后跳过 `src/script.js` 旧 OpenAI 消息准备/故事串/Token 计数等重复预处理；清理 `src/scripts/openai.js` 零引用僵尸函数 `createAgentPromptSnapshot`（`createPromptAssemblyRuntime` 仍服务于 Legacy `prepareOpenAIMessages`，`assembleOpenAIChatCompletionPrompt` 等仍服务于 `tests/webview/{additional-parameters,preset-tool-entries,prefill-reasoning}.test.mjs`，留待 Phase 3/4 随旧前端壳一并退场）。
2. **修补确定性状态脑裂与统一后端 GC**：
   - 不可达分支状态 GC 收回 Rust 单 SQLite 事务计算（`prune_persisted_chat_states`），由后端在工作区非活跃门禁下校验 `stable_chat_id` 并跨共享工作区的全部已落盘聊天计算可达祖先闭包，替代旧并行清理路径；
   - 切 Swipe（`loadFromSwipeId`）、新建 Swipe（`REGENERATE`）、删除 Swipe（`deleteSwipe`）与删除消息统一重投影分支状态（含 `variables` 与 `timed_world_info`），无状态分支显式回退根状态，投影失败回滚快照并阻断保存；
   - 原生编译前在事件与扩展宏替换完成后统一等待并校验 `settings`/`metadata`/`chat` 在途保存结果；聊天提交回写 Rust 返回的 `ChatVariableProjection`；输出副作用固定目标聊天与消息快照并先确保消息落盘；`timedWorldInfo` 按 ST 有效扫描长度换算并纳入 Rust reconcile；
   - 修复 `src/scripts/group-chats.js` `createGroup()` 的 `NaN` 漏洞与范围校验。
3. **打包 staging 瘦身**：通过 `scripts/stage-frontend-dist.mjs` 与 `scripts/tauri-before-build.mjs` 将生产前端在临时目录校验后替换发布到 `dist-frontend/` 作为 `tauri.conf.json` 的 `frontendDist`，剔除 `*.test.*` 与未编译 `.ts`/`.tsx`/`.d.ts` 源码（`--skip-web-build` 时仍同步/校验 staging）。
- **验收**：`pnpm run check` 全绿，安装包前端产物不再包含测试文件与未编译 TS 源码。

### Phase 1：原生三件套补齐至 95% 社区兼容
1. **Async EJS + `@INJECT` 三模式**：`tt-adapter-prompt-template` 升级 `async` IIFE、`print`/`evalTemplate`/`define(fn)`、轻量 `_`、未启用世界书 `@INJECT`（`pos`/`target`/`regex`）与 `[GENERATE:BEFORE/AFTER]`；群聊/`continue`/`impersonate` 接入 Rust `ContextCompiler`。
2. **Rust 变量宏 + 6 级作用域**：`tt-domain/src/macro_engine.rs` 实现 `{{get/format_*_variable::path}}`（YAML + 过滤 `$` 键）；`ChatStateService` 扩展 `preset`/`character`/`script` 作用域与负索引楼层。
3. **Sandbox Local Sync Mirror + API 补齐**：升级 `sandbox-prelude.js` 同步镜像与乐观写队列；内置离线库（`_`/`YAML`/`zod`/`$`/`toastr`）与 importmap；补齐新版 `Worldbook` API、`getCurrentMessageId`、`updateVariablesWith`、双事件表与声明式 Overlay 槽位。
4. **SQLite v7 `scripts` 表 + `Scoped Script Runtime`**：提取导入角色卡/预设中的 `tavern_helper`（对象/tuple/旧字段）；实现无头沙箱 iframe 管理器、哈希授权条与原生快捷按钮栏。
- **验收**：覆盖 MVU 变量结算、多级脚本按钮、嵌套 `await getwi`、`@INJECT` 三模式、Swipe 分支变量回滚、越界 DOM 拦截的端到端测试全绿。

### Phase 2：Rust 后端纯化与存储/同步收敛
- SQLite 补齐 `presets`（v8）与 `world_edges`（v7）表（退役世界书 `TriviumDB` 依赖、合并双 `redb`）；Provider Wire-Format 外移与 `CanonicalMessage` 贯通；拆分三大 God Service、分组 `AppServices`、合并分块上传命令；TT-Sync 在保持 `ttsync-core` v2（`ManifestV2`/`SyncPath`）与现有服务端 100% 兼容的前提下完成 SQLite 权威投影收敛（含 v8 `presets` 在模块化 `sqlite_sync_projection/` 中的收口；原生实体增量 `ttsync` v3 协议留待 Post-Phase-4 演进）；长尾协议配置化与裁剪（下线内置 SD/Horde/冷门后端）。
- **验收**：`pnpm run check:rust-boundaries`、`pnpm run test:rust`、`pnpm run test:perf` 通过且内存/延迟改善。

### Phase 3：并行建设 Native React 19 Shell（双入口灰度验收）
- 以独立入口并行落地全套原生 React 19 UI（聊天流/分支树/角色/世界书/预设/脚本/Agent/Assistant/MCP/设置），复跑 Phase 1 全部社区实卡测试集与多端实机体验验收。

### Phase 4：正式切壳、清旧与领域模型解绑（已转向独立分叉「留皮换骨」路线，历史切壳提交保留于 `a613a0e5`）
- **最终落地决策（独立分叉「留皮换骨」路线：保留完整 TauriTavern 前端壳 + 全量 Rust 后端与 React 岛屿升级）**：
  - 鉴于 TauriTavern 既有前端包含更完整的多抽屉能力（人设管理、群聊、高级格式化、主题/壁纸、扩展、TT-Sync v2 / LAN 同步、Agent / MCP、移动与 OLED 适配等），主干工作区保留完整 TauriTavern 前端（唯一入口 `src/index.html`），同时完整交付 **Phase 0–2 全部 Rust 原生后端升级**（SQLite v8 统一存储、`CanonicalMessage` IR、Rust 原生 Prompt 编译器、QuickJS 异步 EJS、隔离楼层沙箱、`vectors-v2.redb`、4 路混合世界书召回）与 **Phase 4 后端安全强化**（单 SQLite 事务原子保存 LLM 连接与密钥、`create_only` 冲突保护、角色导入契约测试与重命名回滚确定性测试）。
  - 在 Phase A 已按「留皮换骨」路线彻底退役双壳残余 `native-shell`（移除 `src/native.html`、`src/scripts/tauri/ui/native-shell/` 与对应 `native_shell` Rust 命令/契约测试；历史切壳参考仍保留于 Git 提交 `a613a0e5`），并将脚本管理器迁入第一方 React 岛屿 `src/scripts/tauri/setting/script-manager-app/`（由 `tauritavern-settings` 统一构建为 `script-manager.bundle.js`）。
  - 后续收敛决策进一步退役原生 TavernHelper（`TavernHelperService`）、`ScriptService`、`Scoped Script Runtime` 与内置 `script-manager-app` / `ScriptActionBar`，避免与第三方 `JS-Slash-Runner` 长期并行维护；保留内置 `code-render`（`tt-sandbox` 隔离代码块预览）与轻量原生 Rust `PromptTemplateService`。
