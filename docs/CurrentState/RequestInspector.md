# 请求查看器

请求查看器显示一条 LLM 请求实际发出了什么、收到了什么，以及下一次发送会发出什么。本文说明这些内容从哪里来。接口见 [Dev API](../API/Dev.md)。

## 1. 管线

| 段 | 输入与输出 | 位置 | 规则 |
| --- | --- | --- | --- |
| 编译与出处 | 聊天、预设、世界书与 EJS 模板 → 生成 payload + 原生 `PromptProvenanceDto` | 应用层（`ContextCompilerService`） | 预览（只读事务）与真实发送共用 |
| 准备 | 生成 payload → 原生 payload（剥离内部 `_tauritavern_provenance`、`_tauritavern_fetch_rewrite`） | 应用层（`ChatCompletionService`） | 不写状态，发送与预览共用 |
| 构造 | 原生 payload → 线路请求 | 适配器 | 不联网，发送与描述共用 |
| 记录 | 线路请求、响应与 `provenance` → 文件 | 日志装饰器 | 一条记录要么文件齐全且可见，要么不存在 |
| 合并 | 事件流 → 响应文档 | 读取时 | 只重组收到的内容 |
| 投影 | 请求体、响应文档与 `provenance` → 结构化视图 | 读取时 | 格式的语义只在这里 |
| 渲染 | 结构化视图 → 可读文本 | 读取时 | 不知道线路格式，直接消费原生 `provenance` |

预览走前三段，日志从第四段开始，两者显示的都是线路请求并共享同一份 Rust 原生 `PromptProvenanceDto`。它们由同一个函数得出请求体、`endpoint` 与 `model`，预览到的请求就是随后发出并记录的请求，例外见[第 3 节](#3-准备与预览)。

- 生成 payload 是前端交给 Rust 命令的中间格式。
- 原生 payload 是各家的原生格式，已经过 Additional Parameters 的覆盖与 Prompt Caching。
- 线路请求是实际发出的请求行、请求头与请求体。请求体由适配器决定，可以与原生 payload 不同。
- 记录的响应是 repository 交给上层的内容：非流式是归一化后的文档，流式是交给前端的事件流，见[原生模型 API](NativeApiFormats.md#1-格式与链路)。

## 2. 编译与原生出处

- 预览与发送走同一套 Rust `ContextCompilerService`（冻结前缀 `StaticPrefix` + 追加历史 `AppendOnlyHistory` + 尾部易变参考区 `EphemeralTail`），不再依赖前端子串猜测或跨 WebView 折返组装。
- 预览强制以 `TemplateExecutionMode::ReadOnlyPreview` 运行：不写聊天记录、不写变量/SQLite 脏状态、不推进世界书定时效果；变量读写与 `@INJECT` 指令全部在内存 overlay 上模拟并记入 `provenance.templateTrace`。
- 编译产出的 `PromptProvenanceDto` 结构化记录每个编译段的区域（`StaticPrefix` / `AppendOnlyHistory` / `EphemeralTail`）、来源类型、token 估算、静态前缀指纹、世界书分级召回追踪（`worldInfoTrace`：有效预算、安全上限、插入策略、按池 token 分布 `pools`、L0/L1/L2/Dropped 级别、作用域、动态蓝灯 KV 缓存隔离标记、EJS 事务回滚标记与引擎诊断）以及 EJS 模板追踪（`templateTrace`：求值段、耗时、变量模拟变更与注入指令）。
- 发送阶段由 `ChatCompletionService` 提取内部 `_tauritavern_provenance` 传递给日志装饰器并在发往上游前剥离；日志记录将其随 `meta.json` 持久化，供历史日志查看与对比复用。

## 3. 准备与预览

- 预览调用原生 `compile_chat_context_preview` 命令，由前端 `compile-preview-context.js` 收集当前聊天/角色/预设上下文与当前连接覆盖参数后直接交 Rust 完成只读编译、原生 payload 准备与 `describe_request` 线路描述。
- 预览不发送网络请求，不需要[用户端点](UserEndpointAccess.md)授权，也不落盘任何聊天/变量/世界书状态。
- 预览失败只回给调用方，不作为后端错误提示。

预览与随后的发送在这些地方可以不同：

- 只有真实发送才做的事不在预览中：将用户输入写入聊天历史、提交 EJS/宏变量变更到分支状态树、以及推进世界书 sticky/cooldown 定时状态。
- 依赖随机性的宏与世界书概率掷骰在每次编译时重新取值。
- 真实发送时，插件可以改写 `window.fetch` 收到的请求体。预览不经过这一环节。

### 3.1 插件 fetch 改写

`openai.js` 与 `custom-request.js` 通过 `tauri/main/services/ai/fetch-rewrite-observer.js` 暂存序列化正文，以内部头 `X-TauriTavern-Fetch-Id` 关联宿主路由。路由取走记录，未命中路由时由 fetch 结束或失败后的清理释放。缺失关联头或正文完全相同时不生成摘要。只能观察这两个边界之间的净变化，无法据此确定具体插件。

正文不同时，日志的 `meta.json` 和日志视图将 `fetchRewrite` 与 `provenance` 并列保存。折叠提示展示 UTF-8 字节数、消息总数与增删改计数、变化的顶层字段名和可展示的模型名。摘要不保存正文、请求头或凭据值。仅序列化格式变化也可能产生摘要。此提示不影响大纲和对比使用的编译出处判断。

消息计数按内容估算：去掉相同首尾后，按最长公共子序列对齐未变消息，间隙内先配对为修改，剩余计为增删。若对齐表超过 100 万格，改为从末尾逐条比较差异区，限制内存使用。

## 4. 线路请求

- 适配器分两步发送：先定出方法、URL、请求头与请求体，再取用 HTTP 客户端发出。`describe_request` 只走第一步，给出的就是会发出的请求。
- 描述回答请求怎样构造，不回答它是否发出。构造不出请求时没有描述，记录的请求体是原生 payload。
- 需要联网换取的凭据不在第一步换取，描述里是占位值。
- 请求头只列请求自身设置的头与客户端的 `User-Agent`。HTTP 客户端另外补上的头、每次连接重新生成的头不在其中。
- 运行在 WebSocket 会话上的请求，描述的是建立会话的握手，请求体是开始这一轮的消息。
- 凭据在适配器内替换为 `[redacted]`。请求头或查询参数的名称表明它是凭据，或它的值等于连接配置里的密钥，就按凭据处理；其余的头是实际发出的值。

## 5. 记录

- 一条记录是请求体、响应与 meta 三个文件。meta 保存索引字段、错误信息、响应文件的种类、请求描述以及原生编译出处（`provenance`，存在时保存），不保存派生投影视图。
- 记录在后台任务中完成，不阻塞响应。日志故障不影响生成结果与流式转发。
- 流式生成被调用方中途放弃时，记录照常完成：结果记为取消，响应是已收到的事件。被取消的非流式请求不留记录。
- 写入前把内联媒体换成只含类型与长度的占位标记，预览同样处理。辅助请求不记录。

## 6. 视图

类型定义在 `tt-contracts`，字段见 [Dev API](../API/Dev.md#4-requestinspectorproject-contract)。

- 请求视图从请求体投影，按请求体自身的容器键识别格式。`http` 是记录下来的请求描述，不从请求体派生。
- 流式事件先合并成与非流式响应同形状的文档，再由同一个入口投影。
- 消息带 `native` 时内容取 `native`，否则按 OpenAI 形状投影。两者是同一份内容，只显示一份。
- 可见推理只取一处，加密的推理状态显示为 `nativeState`。视图不认识的结构归入 `other`，原样给出。
- 结束原因与用量读记录下来的值：流式是服务商的原文，非流式是适配器归一化后的值。
- `error` 是记录的失败信息，没有时取流内的错误事件。流内错误不会使记录标为失败。

合并与推理取值在适配器里另有一份，供实时生成使用。适配器遇到中途结束的流、多个候选或错误事件即报错，查看器要显示这些，所以保留一份不拒绝输入的实现。修改一份时核对另一份。

## 7. 界面

界面岛只渲染视图与组装结果，不认识线路格式。入口有两类：Prompt Manager 头部的"预览请求"打开预览，设置、快捷入口与 `/llmlog` 打开最新一条日志。

- 三种看法出自同一份视图。结构是一份大纲，一段一行，点开才是正文；Payload 是请求行、请求头与请求体的树；对比见[第 8 节](#8-对比)。
- 大纲的一行是一个文本段、一次工具调用、一个工具结果、一段思考、一个媒体或一个未识别的块，同一条消息的行共用一条角色色带。连续的对话消息超过 6 条时，除最后 2 条外折成一行。
- 预览与原生编译日志的行直接展示后端给出的原生 `PromptProvenanceDto`（区域分组、出处标签、token 估算、静态前缀指纹、世界书按池预算占比条 / 淘汰原因 / 动态蓝灯 KV 隔离 / EJS 回滚轨迹与条目直达跳转，以及 EJS 模板求值/变量变更轨迹），不再做前端子串猜测；未附带 `provenance` 的历史旧日志仍按消息与内容块大纲正常展示。
- 树上折叠节点的摘要取自大纲里同一路径的行；没有对应行的对象按通用规则，数组里的对象只列出与兄弟不同的标量。
- 搜索是筛选：结构只留下命中的行，Payload 只留下通向命中的分支。
- 页面上的内容不随请求变大：没有展开的部分不渲染，长正文先截断，子节点分批显示。
- 有含义的颜色是四种角色色与对比的增、删两色，都是 `.tt-ri-root` 上的自定义属性，主题可以覆盖。增删同时有行首的符号。

## 8. 对比

对比把选中的请求与一条基准相比。结果仍是一份大纲，用同一套渲染与搜索：有变化的行逐条列出，相同的行折叠。只比较请求。

- 比较的是每一行发出的内容，文本末尾的空白不算。
- 聊天与预设放置的内容分开对齐，按深度插入的条目才不会随聊天增长显示为变化。
- 两条请求按同一粒度比较。合并消息只在两边都有组装结果时逐段比较，否则两边都按整条消息。
- 基准默认是时间上紧挨在前的一条。预览另有"上一次预览"：与当前预览不同的最近一次预览，由外壳保存，弹窗关闭后仍在。

## 修改入口

Rust 路径相对 `src-tauri/crates/`，前端路径相对 `src/`。

- 编译与原生出处：`tt-application/src/services/context_compiler_service.rs`、`tt-application/src/services/prompt_template_service.rs`、`tt-application/src/services/world_info_engine_service.rs`、`tt-adapter-prompt-template/src/`
- 预览编排：`tauri/main/services/dev-logging/compile-preview-context.js`、`tauritavern/src/presentation/commands/chat_completion_commands.rs`（`compile_chat_context_preview`）
- 视图类型：`tt-contracts/src/observability.rs`（`LlmApiLogViewDto`、`PromptProvenanceDto`、`TemplateEvalTraceDto`、`WorldInfoRetrievalTraceDto`）
- 准备与预览命令：`tt-application/src/services/chat_completion_service/mod.rs`
- 构造与凭据替换：`tt-adapter-llm-http/src/provider_request.rs`，各家的 `generation_request` 在 `http_chat_completion_repository/`；端口在 `tt-ports/src/repositories/`
- 记录与存储：`tauritavern/src/infrastructure/logging/llm_api_logs/` 的 `request.rs`、`recording.rs`、`store.rs`、`types.rs`、`files.rs`
- 合并、投影与渲染：同目录 `readable/`
- 适配器里的另一份合并：`http_chat_completion_repository/` 的 `openai.rs`、`claude.rs`、`gemini.rs`、`normalizers.rs`
- 调试包：`tauritavern/src/infrastructure/logging/dev_bundle.rs`
- 命令与宿主 API：`tauritavern/src/presentation/commands/`、`tauritavern/src/app/dev_observability.rs`，`tauri/main/api/dev.js`、`types.d.ts`
- 界面：`scripts/tauri/setting/request-inspector-app/`（名称与出处映射 `source-names.ts`，大纲 `outline.ts` 与 `outline-message.ts`，详情与追踪渲染 `SubjectView.tsx`，树 `json-tree.ts`，对比 `compare*.ts`，序列比较 `text-diff.ts`），外壳与入口 `scripts/tauri/setting/request-inspector.js`
