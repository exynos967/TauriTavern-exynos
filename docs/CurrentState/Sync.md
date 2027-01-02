# 同步（LAN Sync / LT-Sync Policy v2）

LAN Sync 与远端 LT-Sync 共用 **LT-Sync Policy v2**（`DATASET_POLICY_VERSION = 2`）的数据集目录、计划、传输与提交语义。本文说明职责与稳定契约，具体字段、参数和默认值以源码为准。

## 架构与数据方向

| 拓扑 | 连接与传输 |
| --- | --- |
| LAN Sync | 设备间通过 HTTPS（SPKI 固定证书 + Ed25519 会话）连接；支持附近发现、手动地址和配对链接。上传通过请求对端回拉完成。 |
| LT-Sync | 通过远端服务端邀请链接（`lumentavern://lt-sync/pair?v=2&...`）绑定远端服务，支持直接上传和下载。 |

应用层负责配对、偏好与作业编排，`tt-adapter-sync` 承载网络、工作区与共享传输引擎，`SqliteSyncProjection` 负责 SQLite 主存储记录包的按需投影与原子提交，Tauri host 负责命令、事件与平台能力。分层遵循[后端结构](../BackendStructure.md)。

## Policy v2 数据布局与投影模型

LT-Sync Policy v2（`DATASET_POLICY_VERSION = 2`，Profile 为 `lumentavern.default`、`lumentavern.full`、`agent.run_history.full`，服务端布局模式为 `LayoutMode::LumenTavern`）将同步对象清晰划分为两类，**完全移除了旧版 `tt-sync` 虚拟 SillyTavern 平面文件兼容层与已退役脚本路径的兼容分支**：

1. **SQLite 原生记录包（`_lumen/records/.../*.lrec.zst`）**：
   - 设置分区（`settings.core`、`settings.appearance`、`settings.presets`、`settings.layout`）、密钥（`secrets.api_keys`）、角色卡元数据（`character.cards` 下的 `_lumen/records/characters`）、用户设定偏好（`character.avatars` 下的 `_lumen/records/settings/persona_state.lrec.zst`）、聊天历史与扩展 KV（`chat.character.history`、`chat.group.metadata`、`chat.group.history`）、世界书（`world.info`）、世界书编译 IR（`world.compiler_ir`）、预设与提示词、快捷回复、主题与移动 UI、MCP 服务器与目录（独立一等数据集 `mcp`）、扩展 KV（`extensions.store` 下的 `_lumen/records/extension_kv`）、备份快照（`backups`）以及 Agent 记录（`agent.profiles`、`agent.llm_connections`、`agent.persistent_state`、`agent.run_journal`、`agent.run_context`、`agent.tasks`、`agent.checkpoints`）均直接从 SQLite 投影为 zstd 压缩记录包。
   - **路径编码与大小写安全**：记录包路径键采用小写 Base32（RFC 4648，无填充）分段编码（`k_<base32>.lrec.zst`），在大小写不敏感文件系统（macOS APFS / Windows NTFS）上保持严格双射且永不冲突。
   - **Fail-closed 隔离与流式暂存上限**：`_lumen/` 树在客户端本机磁盘上**永不落盘为正式数据**；本地磁盘扫描（`tt_sync/fs.rs`）对 `_lumen/` 实施纵深排除，工作区（`sync/workspace.rs`）对任何未被 `SqliteSyncProjection` 认领的 `_lumen/records/` 路径直接 fail-closed 拒绝，绝不回退到磁盘读写或删除。拉取记录包时以单文件 257 MiB 上限（`MAX_STAGED_RECORD_BYTES`）流式写入能力绑定的临时暂存目录（`_tauritavern/.staging/sync-pull-<uuid>`），再在单一 SQLite 事务中原子提交并清理暂存目录。
2. **角色卡头像与纯静态磁盘资产**：
   - **角色卡头像 PNG（`default-user/characters/<stem>.png`）**：以纯原始 PNG 字节透传，**不再为同步重编码 PNG 或读写 PNG 内嵌 JSON 块**；同时由 `SqliteSyncProjection` 统一纳管暂存，在 `commit()` 的同一 SQLite 事务内写入 `pending_character_avatar_ops` 并在事务提交后原子落盘，确保同批次任意 LREC 校验失败回滚时目标磁盘 PNG 零半写。outbox 在常规发布与崩溃恢复重放两条路径均严格保留并还原源端精确的 `modified_ms`，确保二次扫描立即收敛且 `PreferNewer` 比较真实修改时间而非落地时钟。`PreferNewer` 按角色头像维度成组比较元信息与头像 PNG 的最新修改时间，避免卡片 JSON 与头像分裂。
   - 用户头像（`default-user/User Avatars`）、背景、媒体资源、缩略图、用户文件/工作流、向量库（`vectors`）、扩展源码/第三方扩展/扩展磁盘存储、Agent 技能（`agent.skills`）、Agent 工作区运行产物（`agent.run_workspace_projection`、`agent.run_tool_io`、`agent.workspace_outputs`、`agent.workspace_scratch`、`agent.model_responses`）以及 `extensions.databases`（TriviumDB）均为普通磁盘文件或专用命名空间传输。
   - 磁盘文件原子写入使用 `.ltsync.tmp` 临时后缀（与 `ttsync-core` 排除规则一致）。

## 数据范围、模式与写入约束

- 两种拓扑使用同一份 `ResolvedDatasetPolicy`（`DATASET_POLICY_VERSION = 2`），作业范围由用户的 `DatasetSelection` 决定。新增数据类型应进入统一策略；面板只选择数据集，不维护路径规则。
- `world.compiler_ir`（`_lumen/records/world_compiler_ir`）与 `mcp`（`_lumen/records/mcp`）为 Policy v2 一等数据集，默认包含在 `lumentavern.default` 中；`mcp` 不再搭车 `extensions.store`。
  - **MCP 凭据默认剥离与端点绑定**：普通 `mcp` 数据集仅同步服务器注册配置与工具目录，**自动剥离认证请求头（`headers`）**并对携带非空 `headers` 的入站普通记录 fail-closed 拒绝；接收端仅在 `endpoint` 未变化时保留本机既有请求头，一旦 `endpoint` 变更即清空本机请求头（绝不迁移至新端点）。仅当用户显式勾选敏感数据集 `secrets.api_keys`（覆盖 `_lumen/records/secrets/` 目录）时，常规 API 密钥（`_lumen/records/secrets/api_keys.lrec.zst`）与按服务器独立投影、绑定 `endpoint` 的 MCP 认证请求头（`_lumen/records/secrets/mcp_headers/k_<base32>.lrec.zst`）各自作为独立记录安全同步，从而在 Incremental 模式下精确保留目标端独有的常规密钥或本地 MCP 请求头，并在 Mirror 模式下精确删除远端已清空/移除的常规密钥或 MCP 请求头。
  - **世界书编译 IR 内容指纹绑定与本地修订号重映射**：`world.compiler_ir` 仅在 IR 编译自世界书当前修订号时导出内容指纹（`content_sha256`），提交时将 `world_ir_book_manifests.book_revision` 重映射为本机 `world_books.revision` 以直接被 `WorldCompilerService` 复用；未重新编译的陈旧 IR 不携带内容指纹，因此既不会被接收端误重绑为新鲜缓存，也不会在 Mirror 同步时误删目标端已有的有效 IR；若本机世界书较新（如 `PreferNewer` 保留了新版世界书）导致内容指纹不匹配，同样安全跳过陈旧远端 IR 并保留本机 IR；单书增量更新 IR 时保留其他世界书指向它的跨书依赖边。
- **Agent 数据集边界保护**：默认 Mirror 模式删除 `agent.run_journal` 时，若目标端仍存在未选中的 `agent.run_context`、`agent.tasks` 或 `agent.checkpoints` 子记录，不会级联清空子表，而是将父运行行降级保留为 `detached_stub`，并允许脱离 Journal 独立同步的续接材料继续向第三方设备扫描与传递（同时严格校验 `scope_id` 一致性）。
- 同步自身的身份、配对记录和配置（`default-user/user/lan-sync/`），以及本机缓存（`default-user/user/cache/`、`_tauritavern/prompt-cache/`、`_tauritavern/.staging/`、`_tauritavern/library.db*`），始终排除在同步范围之外。用户密钥（`secrets.api_keys`）、缩略图、向量库、备份、TriviumDB 与重型 Agent 运行材料默认关闭，需显式选择或使用 `lumentavern.full`。
- **同步模式与覆盖策略**：
  - `SyncMode::Incremental`：仅新增与更新所选范围内的记录/文件，保留目标端独有项。
  - `SyncMode::Mirror`：在所选数据集范围内同步新增、更新并删除目标端独有项；未选中的数据集（如 `secrets.api_keys`）完全不受影响。目录清理严格限制在对应数据集边界内。
  - `OverwritePolicy::Exact`：以同步源为权威覆盖同路径记录/文件。
  - `OverwritePolicy::PreferNewer`：保护目标端修改时间严格更新的同路径记录/文件，依赖设备时钟基本同步。覆盖策略归逻辑发起方所有，贯穿手动与自动同步。
- Agent 续接时按需校验所选 Run 的本地 checkpoint 与运行材料。Full 范围包含恢复材料，默认核心历史不足以恢复；恢复资格不依赖同步作业状态。同步不提供跨设备运行锁或活动快照一致性。
- 本地同步写入与扩展安装、更新等变更共用互斥门禁，冲突时直接失败；只发送远端回拉请求的作业不占用本地写入许可。同步范围不支持符号链接。
- 每个静态文件原子发布并保留修改时间；增量判断依赖大小和修改时间。失败后已完成的文件保留，重试重新扫描并计算计划，不提供 bundle 字节级断点续传。
- 成功或部分失败导致本地数据变化时，必须经 `ServiceCacheReconciler` 刷新相关运行时缓存并发送带数据集作用域的 `sync:applied` 事件（含 `world.compiler_ir` → `world_info`、`mcp` → `mcp`）。能力、权限或数据集策略版本不匹配时，在写入用户数据前即刻失败；Sync Panel 要求 bundle 与 zstd 支持。

## 主存储与 TriviumDB 维护锁

同步与 Data Archive 共用统一数据库维护锁（`DatabaseMaintenanceGuard`），覆盖扫描到提交的整个窗口，同时协调 SQLite 主存储（`_tauritavern/library.db`）与 TriviumDB：

- 选择性同步（LAN Sync / LT-Sync）通过 `SqliteSyncProjection` 读写 SQLite，不关闭活跃连接，也无需在 `ServiceCacheReconciler` 中执行整库 `reopen_and_verify()`；拉取时持有独占维护锁，只读推送投影在读取阶段持有共享读租约，与归档换库互斥。
- 归档导入等整库文件替换仍执行 WAL checkpoint 与 `reopen_and_verify()` 完整性校验。
- `extensions.databases`（TriviumDB）以 namespace 为同步和提交单位，整体保留或替换数据库，不合并记录。默认范围不包含，Full 包含；两端均需支持此 scope。`Exact` 以源端为准；`PreferNewer` 比较维护前文件组的最大修改时间，仅在目标严格较新时保留目标。Incremental 保留目标独有的 namespace，Mirror 删除它们。调用方的句柄生命周期见 [Database API](../API/Database.md#维护错误与数据迁移)。

## 独立设置范围

核心设置（`settings.core`）、当前外观与主题（`settings.appearance`）、当前预设与提示词（`settings.presets`）、当前布局（`settings.layout`）和用户设定（`character.avatars`）可独立同步。当前生效配置与预设库、主题库分别选择。

各设置分区由 SQLite 直接投影为独立 `.lrec.zst` 记录包，路径规则由 LT-Sync Policy v2 统一维护。

## LAN 发现与信任

发现只提供设备位置和公开信息，不建立信任，也不触发同步。

配对记录就是信任，只在本机用户经[原生对话框](../FrontendGuide.md#22-原生能力)确认后写入。已配对的设备可以按自己选择的范围读取本机数据，包括密钥。
- 本机发起时，附近设备、手动地址和配对链接先解析出对端，确认后才启动接收服务、发出配对请求，对端用户再确认一次。
- 对端发起时，宿主请页面调用 `lan_sync_review_pairing`，由它询问。
- LT-Sync 远端服务在联系服务器之前确认。

二维码是辅助入口。LAN 配对链接保持 v2 格式，远端 LT-Sync 邀请链接使用 `lumentavern://lt-sync/pair?v=2&...`。

设备名称、平台和地址是可变信息，设备身份与信任独立保存。未固定证书的连接只能读取公开设备信息；配对和数据传输使用 SPKI 固定证书校验。已配对设备更换地址时仍须验证保存的指纹与 DeviceId，保留原有授权和身份。

LAN 上传保留发起方的覆盖策略，但实际回拉使用目标设备的有效 Sync mode；Mirror 删除的执行权在目标端。“请求已接受”与“数据同步完成”是不同结果。

本机广播随接收服务启停，只下载时可以独立发现。发现失败不删除配对或停用仍可用的 HTTPS 连接；停止接收服务不取消已接受的本地下载作业。

本机地址按用途分三类：**可用地址**列出全部非回环 IPv4，包括 VPN 与组网地址；**默认地址**用于配对链接，优先取运行中的广播接口上默认路由所在的地址，广播接口也包括虚拟网桥与 TAP；**回连地址**在配对时取本机到对端路由的源地址。

附近发现使用 mDNS / DNS-SD（`_tauritavern._tcp`）。iOS 受直接组播权限限制，使用系统 Bonjour，macOS 共用这一后端；Android、Windows、Linux 与鸿蒙使用 Rust mDNS。两套后端共享服务信息与设备目录，记录更新和过期由发现后端处理。

LAN 功能受宿主 `sync.lan` 能力门禁和平台权限约束。移动端权限、签名与生命周期要求见 [Android](../AndroidDevelopment.md)、[iOS](../iOSDevelopment.md) 和 [鸿蒙](../OpenHarmonyDevelopment.md)。

## 面板、事件与自动同步

面板通过宿主边界调用后端，传输与调度由 Rust 执行。已保存配置与编辑草稿分离，刷新不会提交或覆盖草稿；设备卡片和自动同步目标共用展示数据，本地备注不改变对端身份。

两种拓扑共用 `sync:job` 表达作业进度和结果。手动作业由命令返回的报告驱动完成提示，后台作业由事件通知，避免重复提示。发现变化与配对完成分开通知；配对完成通知只能在记录保存后发布。

自动同步只在应用进程运行时发起上传，使用独立保存的目标、范围和模式。LT-Sync 目标需要相应写入、删除权限；LAN 目标沿用对端回拉语义，只能将请求已接受记为已发出请求。自动任务不打开手动进度弹窗，也不强制刷新页面。

接收服务随应用启动和自动上传是独立设置。

## 源码入口

| 职责 | 入口 |
| --- | --- |
| 配对与配置用例 | [LAN 服务](../../src-tauri/crates/tt-application/src/services/lan_sync_service.rs)、[LT-Sync 服务](../../src-tauri/crates/tt-application/src/services/tt_sync_service.rs) |
| 作业与自动调度 | [作业协调器](../../src-tauri/crates/tt-application/src/services/sync_job_coordinator.rs)、[自动同步服务](../../src-tauri/crates/tt-application/src/services/sync_automation_service.rs) |
| 作业契约 | [共享 DTO 与事件](../../src-tauri/crates/tt-contracts/src/sync.rs) |
| 网络、存储与数据范围 | [共享同步实现](../../src-tauri/crates/tt-adapter-sync/src/sync/)、[LT-Sync 适配](../../src-tauri/crates/tt-adapter-sync/src/tt_sync/) |
| SQLite 原生投影 | [SQLite 同步投影](../../src-tauri/crates/tt-adapter-storage-userdata/src/sqlite_sync_projection/) |
| 发现协议与运行参数 | [LAN 发现](../../src-tauri/crates/tt-adapter-sync/src/sync/lan/peer_discovery.rs) |
| Tauri 集成 | [服务装配](../../src-tauri/crates/tauritavern/src/app/composition/services/sync.rs)、[事件与待确认请求](../../src-tauri/crates/tauritavern/src/infrastructure/sync_host.rs)、[配对对话框](../../src-tauri/crates/tauritavern/src/presentation/commands/sync_pairing.rs) |
| 前端交互 | [面板与 Controller](../../src/scripts/tauri/setting/sync-app/)、[宿主适配](../../src/scripts/tauri/setting/setting-panel/sync-popup.js) |
