<div align="center">

<img src="docs/images/lumentavern-logo.svg" alt="LumenTavern" width="420">

# LumenTavern

**基于 Rust（Tauri v2）与 SillyTavern 前端生态打造的原生桌面与移动应用**

**简体中文** · [English](README.en.md)

[GitHub Releases](https://github.com/exynos967/LumenTavern/releases) · [Issues](https://github.com/exynos967/LumenTavern/issues)

[![Release](https://img.shields.io/github/v/release/exynos967/LumenTavern?style=flat-square&color=1f9d96)](https://github.com/exynos967/LumenTavern/releases/latest)
[![License](https://img.shields.io/github/license/exynos967/LumenTavern?style=flat-square)](LICENSE)
[![Stars](https://img.shields.io/github/stars/exynos967/LumenTavern?style=flat-square&labelColor=black&color=ffcb47)](https://github.com/exynos967/LumenTavern/stargazers)
[![Issues](https://img.shields.io/github/issues/exynos967/LumenTavern?style=flat-square&logo=github)](https://github.com/exynos967/LumenTavern/issues)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux%20%C2%B7%20Android%20%C2%B7%20iOS-1f9d96?style=flat-square)](https://github.com/exynos967/LumenTavern/releases)

</div>

## 下载与获取

<div align="center">

[![⬇ 下载 LumenTavern](https://img.shields.io/badge/%E2%AC%87_%E4%B8%8B%E8%BD%BD-LumenTavern-1f9d96?style=for-the-badge)](https://github.com/exynos967/LumenTavern/releases)

**前往 [GitHub Releases](https://github.com/exynos967/LumenTavern/releases) 下载各平台预编译安装包，或参考下方指南从源码自行构建**

[![Windows](https://custom-icon-badges.demolab.com/badge/Windows-0078D6?logo=windows11&logoColor=white&style=flat-square)](https://github.com/exynos967/LumenTavern/releases)
[![macOS](https://img.shields.io/badge/macOS-000000?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![Linux](https://img.shields.io/badge/Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://github.com/exynos967/LumenTavern/releases)
[![Android](https://img.shields.io/badge/Android-3DDC84?style=flat-square&logo=android&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![iOS](https://img.shields.io/badge/iOS-0D96F6?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![HarmonyOS Beta](https://img.shields.io/badge/HarmonyOS-Beta-000000?style=flat-square&logo=harmonyos&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)

</div>

> [!TIP]
> **Windows 便携版**（Portable）：需系统已安装 WebView2 运行时。
>
> **鸿蒙用户（Beta）**：Release 里的 HAP 适用于 HarmonyOS NEXT。请使用自己的证书签名安装，推荐使用 [Auto-Installer（小白调试助手）](https://github.com/likuai2010/auto-installer/)。当前仅在模拟器上进行过测试。
>
> **安全模式恢复**：应用无法正常打开时，在 3 分钟内连续退出并重新打开 LumenTavern 5 次，应用会询问是否进入安全模式。

## 这是什么

LumenTavern 是基于 **Rust（Tauri v2）** 与 [SillyTavern](https://github.com/SillyTavern/SillyTavern) 前端生态打造的原生桌面与移动应用：前端完整保留并延续上游交互体验，后端则由 Rust 原生驱动，带来更低开销、更强数据可靠性与更丰富的本地工程能力。

不需要安装 Node.js，不需要命令行，开箱即用。你的角色卡、聊天记录、预设、世界书与前端扩展均保持良好兼容。

> 注：LumenTavern 是独立维护的开源项目，并非 SillyTavern 官方客户端。LumenTavern 完全免费且开源，遵循 AGPL-3.0 许可协议。请在使用前仔细阅读许可条款。

## 特性亮点

- 🖥️ **全平台原生体验**：覆盖 Windows、macOS、Linux、Android、iOS，桌面与移动一致体验；原生鸿蒙（HarmonyOS NEXT）处于 Beta 支持
- 🗄️ **本地 SQLite 数据库存储**：采用原生 SQLite 引擎管理本地结构化数据，提供更高吞吐读写、事务一致性与可靠持久化
- 🧠 **智能世界书编译器**：内置离线 IR（中间表示）编译、条目依赖图分析与混合检索管线，显著提升大型世界书的命中精度与触发性能
- 🎭 **SillyTavern 生态兼容与扩展管理**：兼容角色卡、聊天记录、预设与世界书格式；内置原生 Git，可直接在界面内安装、更新与切换前端扩展分支（不支持 Node-only 后端插件）
- 🔄 **内置多设备同步**：支持局域网加密配对同步及远端同步服务自动同步，多端数据无缝流转
- 🤖 **Agent 框架**：集成工具调用、Skills、子代理协同与运行时间线，持续演进
- ⚡ **虚拟滚动长对话渲染**：结合分阶段启动与虚拟滚动长对话渲染，超长聊天记录依然流畅顺滑
- 📦 **一键迁移**：支持 SillyTavern 数据导出脚本与应用内导入，平滑完成迁移
- 🔒 **安全模式与数据自主**：所有数据完全保存在本地设备，支持便携模式与连续异常启动自动触发安全模式恢复

## 性能工程

围绕大数据量读写、高负载长文流式输出与复杂编辑场景，LumenTavern 在存储、内存分配与渲染热路径上做了进一步深化：

- **SQLite 存储与增量持久化**：以原生 SQLite 事务存储与仓储 epoch 只读缓存替代全量文件反复读写，配合按需增量保存、并发版本冲突保护与无状态版本 `O(1)` 跳过全表变量扫描，角色卡、聊天记录与世界书规模增大后读写依然平稳。
- **冷启动与大资源链路减负**：BPE 分词器词表惰性预热、启动磁盘维护后台化；角色卡采用单遍流式解码，内置静态模板的净化与本地化结果持久化缓存。
- **流式渲染与大编辑区防卡顿**：流式输出结合增量 Markdown 块缓存、单次 DOM 净化与自适应帧调度，长对话虚拟列表规避高频强制布局回流与已测消息重复测量；大文本编辑器与隐藏面板延迟 DOM 渲染，减少同步重排与大对象深拷贝。
- **正则编译缓存与超时保护**：后端缓存已编译正则加速高频匹配；遇到高回溯正则超时时自动切换至限时 QuickJS 沙箱执行，避免复杂正则卡死主线程。

## 智能世界书编译器（World Info Compiler）

针对传统关键词世界书在大型设定集下“容易漏触发、关键词维护累、无关设定挤占 Token”的痛点，LumenTavern 内置了原生 Rust **智能世界书编译器**（完全兼容现有 SillyTavern 世界书格式，可在引擎面板自由切换与体检）：

- **离线增量编译与 IR 派生表**：后台按条目/单元将世界书增量编译为持久化 IR（实体别名、分类标签、条件依赖边与分层摘要），以原子方式写入 SQLite 派生表并带并发租约保护；删书、改书与跨设备同步后自动保持一致。
- **多路并行混合检索 + 依赖图传播**：并行融合 **SQLite FTS 作用域全文检索**、**单元级批量向量召回**（支持本地与独立远程 Embedding 通道及查询嵌入缓存）与 **依赖图传播 / 有界本地闭包（PPR）**，即使对话使用别名、代称或隐喻，也能顺着关联设定精准召回。
- **AI RP 检索规划器（副 API 协同）**：支持接入独立副 API（轻量高速模型）结合近期对话进行意图分析与多步检索规划，内置**动态时间预算、条件取消回滚与前台等待状态提示**，兼顾召回质量与首字响应速度。
- **分层细节（LoD）与预算控制**：按相关性与 Token 预算在精简简报与完整原文间动态编排，自动处理极性/互斥条件边、常驻核心设定可见性与活跃规则执行指引，有效压低无关设定对上下文窗口的占用。

**实测参考（`world_compiler_eval --airp-e2e`，14 轮双盲端到端 AI RP 对照，`deepseek-flash` + `Qwen3-Embedding-8B`，去位置偏置裁判）：**

| 指标 | 传统关键词注入（Legacy） | 智能世界书编译器（World Compiler） |
|---|---:|---:|
| Pairwise 双盲裁判胜场（0 报错 / 0 超时） | 4 胜 | **9 胜**（另有 1 平） |
| 检索层关键知识送达率（CtxMark） | 15/17 (88.2%) | **17/17 (100.0%)** |
| Writer 关键事实与规则命中（WrtMark） | 7/12 (58.3%) | **10/12 (83.3%，+25.0pp)** |
| 平均每轮世界书注入 Token（AvgWITok） | 2,167 tok | **525 tok（−75.8%）** |
| 跨轮记忆与查询嵌入缓存 | — | **10/12 轮命中**（续写延迟 4.4s → **2.7s**，−38.4%） |

> 注：在 17 场景多跳规则实盘验收（`--multihop-live`）中，结构化裁判通过率为 **17/17（100%）**、0 上下文违规泄漏，缓存命中时本地混合检索延迟约 **20 ms**。小规模世界书启用副 API 规划时会带来额外的副模型调用开销，该引擎在**多跳关联设定**与**中大型世界书（数千条目级）**下综合收益最为明显。

## 架构速览

本项目 Rust 后端是遵循 Clean Architecture 的 Cargo workspace（`src-tauri/crates/`）：

- **Rust 宿主应用与组合根**：Tauri host、命令分发层与依赖装配组合根
- `tt-application` · `tt-ports` · `tt-domain` · `tt-contracts`：用例、端口、领域模型与跨 crate 契约
- `tt-adapter-*`：SQLite 存储、智能世界书编译与混合检索、HTTP、媒体、同步、扩展、分词等具体适配器实现

前端基于 SillyTavern 前端生态与模块化 Tauri 注入层（`src/tauri/main/`），经前端宿主平台 ABI 桥接层与 Rust 后端通信。详情请见 [docs/BackendStructure.md](docs/BackendStructure.md) 与 [docs/FrontendGuide.md](docs/FrontendGuide.md)。

<details>
<summary><b>🛠 从源码构建与开发</b>（前置要求 · 常用命令 · Tauri Pilot · 便携构建 · FasTools）</summary>

**前置要求**：Rust stable（支持 edition 2024）· Node.js 22.13+ · pnpm 11 · Tauri CLI

```bash
git clone https://github.com/exynos967/LumenTavern.git
cd LumenTavern
pnpm install
```

**常用命令**：

```bash
pnpm run check         # 前端 guardrails/类型/契约 + Rust dev check
pnpm run web:build     # 构建前端资源包（Rspack）
pnpm run tauri:dev     # 桌面开发模式
pnpm run tauri:build   # 构建桌面发行包
pnpm run android:dev   # Android 开发模式
pnpm run ios:dev       # iOS 开发模式
```

**Tauri Pilot（AI Agent 界面调试）**

项目已接入 [Tauri Pilot](https://github.com/mpiton/tauri-pilot) 的开发专用插件与权限。它让 AI Agent 通过可访问性快照检查和操作桌面端、Android 与 iOS 模拟器中的 WebView；普通开发与发行命令不会启用这项能力。

```bash
cargo install tauri-pilot-cli  # 仅首次需要
pnpm run tauri:dev:pilot       # 桌面
pnpm run android:dev:pilot     # Android，连接前转发 socket，见 docs/AndroidDevelopment.md
pnpm run ios:dev:pilot         # iOS 模拟器
```

应用启动后，在另一终端按以下顺序操作：

```bash
tauri-pilot ping
tauri-pilot snapshot -i
tauri-pilot click @e3          # 使用当前 snapshot 返回的 ref
tauri-pilot diff -i
tauri-pilot logs --level error
```

交互前先取得 snapshot，每次只执行一个操作；异步更新后使用 `wait`，并优先用 `assert` 验证结果。支持 MCP 的 Agent 可将 `tauri-pilot mcp` 注册为 stdio server。

**便携版构建**：使用 `pnpm run tauri:build:portable` 构建便携包（默认输出至 `release/`）；在可执行文件同级目录放置 `portable.flag` 文件即可启用便携运行模式。

**FasTools**：开发与部署调试工具箱。`pnpm run fastools:build` 进行构建，`pnpm run fastools:run` 运行。

平台细节见 [docs/AndroidDevelopment.md](docs/AndroidDevelopment.md) 与 [docs/iOSDevelopment.md](docs/iOSDevelopment.md)。

</details>

## 文档

- [docs/FrontendGuide.md](docs/FrontendGuide.md)：前端架构与扩展指南
- [docs/FrontendHostContract.md](docs/FrontendHostContract.md)：宿主层对外契约
- [docs/BackendStructure.md](docs/BackendStructure.md)：后端 Clean Architecture 与 crate 边界
- [docs/CurrentState/](docs/CurrentState/README.md)：已落地模块的实现状态

## 贡献

欢迎 Issue 与 PR。提交前请阅读 [CONTRIBUTING.md](CONTRIBUTING.md)。除紧急修复外，PR 请以 `dev` 为目标分支。

## 致谢与许可

特别感谢开源项目 [TauriTavern](https://github.com/Darkatse/TauriTavern) 的奠基性工作，同时也感谢 [SillyTavern](https://github.com/SillyTavern/SillyTavern) 与 [Tauri](https://tauri.app/) 及其生态项目 [Cocktail](https://github.com/Lianues/cocktail)、[Tavern-Helper](https://github.com/N0VI028/JS-Slash-Runner)、[LittleWhiteBox](https://github.com/RT15548/LittleWhiteBox)、[MikTik](https://github.com/Darkatse/MikTik)。

以 [AGPL-3.0](LICENSE) 许可发布（与 SillyTavern 同系列许可协议）。

<p align="center"><sub><em>我们尽力用爱打造 ❤️ —— LumenTavern</em></sub></p>
