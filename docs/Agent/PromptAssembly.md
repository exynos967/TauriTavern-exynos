# Prompt assembly（Rust 原生 ContextCompiler）

TauriTavern 已将普通聊天生成、RequestInspector 预览、Chat Agent（根 Agent / 子 Agent / 交接）以及持续 Session（启动与上下文压缩重建）的提示词编译**全部收敛至 Rust 进程内唯一的 `ContextCompilerService`**，不再经过前端 `PromptManager` 或跨 WebView 的 `prompt_assembly_requested` 往返。

## 三段式 KV Cache 友好编译

`ContextCompilerService` 直接从 SQLite 与领域仓储读取单一事实源（Preset、Character、Persona、Chat History、`ChatStateVersion`、世界书单条目索引、ToolCatalog 与 SkillCatalog），产出严格三段式结构：

1. **冻结静态前缀（`StaticPrefix`）**：Preset 静态系统段 + 角色核心设定 + Persona 静态设定 +（仅 Agent 模式）世界书 L0 轻量目录（硬顶 2,000 tokens）+ 预算内的纯静态蓝灯常量条目（`constant = true` 且渲染期未读取易变会话状态）+ Agent 指令、Skill 与可调用 Agent 目录。只要绑定与书目版本未变，前缀字节保持恒定，最大化 KV Cache 前缀命中。
2. **Append-only 历史消息区（`AppendOnlyHistory`）**：按顺序排列的对话历史与完整工具调用/结果组。绝不向历史楼层之间插入动态世界书或实时变量块，确保每新增一轮对话时前序历史字节不变。
3. **尾部易变参考区（`EphemeralTail`，不落盘）**：紧贴本轮输出边界，汇入本轮激活的动态世界书条目（含读取了易变变量/宏的动态蓝灯条目，按同书聚簇与作者原生顺序排布，`atDepth` 高优条目靠近尾端；Standard 单轮模式严格确定性召回且保留完整 L2 原文，Agent 模式保留四路混合召回与 L1 摘要卡按需翻书）、EJS 模板 `@INJECT` 动态注入、分支实时变量摘要与 `post_history_instructions` / 本轮任务包。

编译产物 `CompiledContext` 显式标注 `static_prefix_end_index` 与 `history_end_index` 两个稳定缓存锚点，供 `ChatCompletionService` 按会话/Invocation 作用域隔离的 `PromptCacheKey` 放置缓存断点，并直接产出原生 `PromptProvenanceDto`（含世界书召回轨迹与 EJS 模板执行轨迹）供 RequestInspector 与 LLM API 日志消费。

## 一种编译路径，零跨 WebView 往返

- **Chat Agent 启动**：`startRunFromLegacyGenerate()` 与不传 `promptSnapshot` 的 `startRunWithPromptSnapshot()` 直接调用 Rust `agent_run_handle:start_run`，在进程内调用 `ContextCompilerService::compile_agent_invocation(...)`；仅当调用方显式传入完整 `promptSnapshot` 时才沿既有入口接纳手工快照。
- **委派（SubAgent）与交接（Handoff）**：目标 Profile 的提示词、模型连接、工具与 Skill 目录全部在 Rust 进程内由 `ContextCompilerService::compile_agent_invocation(...)` 独立编译，不发出 `prompt_assembly_requested`，也不挂起等待前端回传。
- **持续 Session 与上下文压缩**：`sessions.send()` 与 `sessions.compact()` 直接调用 `agent_session_handle:start_run`，由 Rust 选取历史（支持编辑消息时的 `beforeSeq` 截断前缀）并按工具协议成组，经 `ContextCompilerService::compile_session_context(...)` 进程内完成初始编译与压缩后重组。
- **提示词快照不落盘组装消息**：运行期间内存保留最终消息和组装请求供压缩后重组；持久化写入 Run 工作区 `input/prompt_snapshot.json`（及子 Invocation 快照）前会剥离组装好的 `messages`，仅保留 `generationParameters`、`contextLimits`、`cacheAnchors`、`frozenRunInputSnapshot` 与 `provenance` 等元数据。

## 一种组装一个 live 例外

`acceptsImages` 决定 Invocation 是否向模型发送工具附带图片与声明 `returnsImages: true` 的扩展工具；省略时公开默认值为 `false`，一经绑定在本次 Invocation 生命周期内固定，供计数、图片注入和 Session 压缩重建共用。

## Skill 与 Agent 目录

Runtime 准备 Invocation 时，将有效 Skill 目录与可调用 Agent 目录统一并入 `StaticPrefix` 中的 Agent 指令段。Skill 目录与工作区 `skills/` 视图共享同一有效绑定；Agent 目录由实际工具权限与目标调用资格决定，规则分别见 [Skill](Skill.md) 和 [多 Agent 协作](SubAgent.md)。

## 预设与连接各管什么

- **Preset**：提供提示词分段布局与生成参数；通过 `PresetDocument` 与宏/EJS 引擎在 Rust 进程内求值。
- **Model Binding**：Profile 的 `connectionRef` 通过 `LlmConnectionService` 解析最终 source、model、endpoint、secret 与路由，并覆盖预设中的旧连接字段；编译过程不修改已保存的预设。
- **EJS 与变量事务**：编译期在 QuickJS 沙箱内求值提示词模板与五级变量作用域（`global` / `local` / `message` / `cache` / `initial`）。预览/干跑强制走 `ReadOnlyPreview` 只读内存 overlay，零 SQLite 脏写；AI 输出副作用仅在入库时经 SQLite 唯一幂等约束原子执行一次。

## 源码

| 位置 | 职责 |
| --- | --- |
| [context_compiler_service.rs](../../src-tauri/crates/tt-application/src/services/context_compiler_service.rs) | 唯一 Rust 原生上下文编译器（Chat / Agent / Session / Preview） |
| [world_info_engine_service.rs](../../src-tauri/crates/tt-application/src/services/world_info_engine_service.rs) | L0/L1/L2 分级与四路混合世界书召回、硬 Token 预算封顶 |
| [prompt_template_service.rs](../../src-tauri/crates/tt-application/src/services/prompt_template_service.rs) | QuickJS EJS 模板求值、五级变量作用域与只读预览/原子输出提交 |
| [chat_state_service.rs](../../src-tauri/crates/tt-application/src/services/chat_state_service.rs) | 分支/Swipe 感知统一状态树（变量、场景工作集、`persist/`） |
| [agent_runtime_service/session_context.rs](../../src-tauri/crates/tt-application/src/services/agent_runtime_service/session_context.rs) | Session 历史选取、分组、计数与压缩重组 |
