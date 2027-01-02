<div align="center">

<img src="docs/images/lumentavern-logo.svg" alt="LumenTavern" width="420">

# LumenTavern

**A native desktop & mobile app built with Rust (Tauri v2) and the SillyTavern frontend ecosystem**

[简体中文](README.md) · **English**

[GitHub Releases](https://github.com/exynos967/LumenTavern/releases) · [Issues](https://github.com/exynos967/LumenTavern/issues)

[![Release](https://img.shields.io/github/v/release/exynos967/LumenTavern?style=flat-square&color=1f9d96)](https://github.com/exynos967/LumenTavern/releases/latest)
[![License](https://img.shields.io/github/license/exynos967/LumenTavern?style=flat-square)](LICENSE)
[![Stars](https://img.shields.io/github/stars/exynos967/LumenTavern?style=flat-square&labelColor=black&color=ffcb47)](https://github.com/exynos967/LumenTavern/stargazers)
[![Issues](https://img.shields.io/github/issues/exynos967/LumenTavern?style=flat-square&logo=github)](https://github.com/exynos967/LumenTavern/issues)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux%20%C2%B7%20Android%20%C2%B7%20iOS-1f9d96?style=flat-square)](https://github.com/exynos967/LumenTavern/releases)

</div>

## Download

<div align="center">

[![⬇ Download LumenTavern](https://img.shields.io/badge/%E2%AC%87_Download-LumenTavern-1f9d96?style=for-the-badge)](https://github.com/exynos967/LumenTavern/releases)

**Download prebuilt packages from [GitHub Releases](https://github.com/exynos967/LumenTavern/releases), or build from source using the guide below**

[![Windows](https://custom-icon-badges.demolab.com/badge/Windows-0078D6?logo=windows11&logoColor=white&style=flat-square)](https://github.com/exynos967/LumenTavern/releases)
[![macOS](https://img.shields.io/badge/macOS-000000?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![Linux](https://img.shields.io/badge/Linux-FCC624?style=flat-square&logo=linux&logoColor=black)](https://github.com/exynos967/LumenTavern/releases)
[![Android](https://img.shields.io/badge/Android-3DDC84?style=flat-square&logo=android&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![iOS](https://img.shields.io/badge/iOS-0D96F6?style=flat-square&logo=apple&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)
[![HarmonyOS Beta](https://img.shields.io/badge/HarmonyOS-Beta-000000?style=flat-square&logo=harmonyos&logoColor=white)](https://github.com/exynos967/LumenTavern/releases)

</div>

> [!TIP]
> **Windows portable**: requires the WebView2 runtime on the system.
>
> **HarmonyOS (beta)**: the HAP in Releases is for HarmonyOS NEXT. Sign it with your own certificate to install it; we recommend [Auto-Installer](https://github.com/likuai2010/auto-installer/). It has only been tested on the emulator so far.
>
> **Safe mode recovery**: if the app fails to open, quit and reopen LumenTavern 5 times in a row within 3 minutes, and it will ask whether to start in safe mode.

## What is LumenTavern

LumenTavern is a native desktop and mobile application powered by **Rust (Tauri v2)** and the [SillyTavern](https://github.com/SillyTavern/SillyTavern) frontend ecosystem. It preserves the familiar SillyTavern frontend experience while replacing the runtime with a high-performance Rust backend featuring local SQLite storage, intelligent world info compilation, and modern engineering capabilities.

No Node.js to install, no command line — just download and run. Your character cards, chats, presets, world info, and frontend extensions stay compatible with SillyTavern.

> Note: LumenTavern is an independently maintained open-source project, not an official SillyTavern client. LumenTavern is free and open source under the AGPL-3.0 license. Please review the license terms before use.

## Highlights

- 🖥️ **Cross-platform native**: Windows, macOS, Linux, Android, and iOS — one consistent native experience everywhere; native HarmonyOS NEXT support is currently in beta
- 🗄️ **Local SQLite database storage**: native SQLite storage engine for structured local data, delivering fast reads/writes, transactional consistency, and dependable persistence
- 🧠 **Smart World Info compiler**: built-in offline IR compilation, entry dependency graph analysis, and hybrid retrieval pipeline for sharper activation accuracy and speed on large lorebooks
- 🎭 **SillyTavern compatibility & extensions**: compatible with character cards, chats, presets, and world info; built-in native Git to install, update, and switch frontend extension branches right in the UI (Node-only backend plugins are not supported)
- 🔄 **Built-in multi-device sync**: encrypted LAN pairing sync and automatic remote sync across devices
- 🤖 **Agent framework**: tool calling, Skills, sub-agents, and a run timeline; actively evolving
- ⚡ **Virtual-scroll long-chat rendering**: phased startup paired with virtual scrolling keeps even massive chat histories smooth and responsive
- 📦 **Smooth migration**: SillyTavern export scripts + in-app import for an easy transition
- 🔒 **Safe mode & data ownership**: all data stays local on your device, with portable mode and automatic safe-mode recovery on repeated launch failures

## Performance Engineering

LumenTavern deepens storage, allocation, and rendering hot paths for large libraries, heavy streaming output, and demanding editing sessions:

- **SQLite storage & incremental persistence**: replaces repeated full-file JSON rewrites with transactional local SQLite, read-only repository epoch caching, incremental saves, conflict guards, and `O(1)` skipping of full-table variable scans when state versions are absent.
- **Leaner cold startup & asset decoding**: lazy BPE tokenizer warmup, backgrounded startup disk maintenance, single-pass streaming character card decoding, and cached sanitization/localization for built-in static templates.
- **Smooth streaming & large-editor responsiveness**: streaming combines incremental Markdown block caching, single-pass DOM sanitization, and adaptive frame scheduling while avoiding forced layout thrashing and redundant height re-measurements in virtualized chats; large text editors and hidden panels defer DOM rendering to avoid synchronous reflows and redundant deep clones.
- **Regex compilation cache & timeout safety**: backend regex caching speeds up repeated scans, while catastrophic-backtracking timeouts automatically fall back to a time-bounded QuickJS sandbox so the UI never freezes.

## Smart World Info Compiler

Traditional keyword-triggered lorebooks struggle at scale with missed triggers, tedious synonym maintenance, and heavy token overhead. LumenTavern ships a native Rust **Smart World Info Compiler** that stays 100% compatible with existing SillyTavern lorebooks and can be toggled or inspected anytime in the World Info engine panel:

- **Offline incremental compilation & derived IR tables**: compiles lorebooks incrementally into persistent IR (entity aliases, categories, conditional dependency edges, and layered summaries) atomically persisted in SQLite derived tables with per-book concurrency leases, staying in sync across edits, deletions, and multi-device sync.
- **Parallel hybrid retrieval & graph propagation**: runs **scoped SQLite FTS full-text search**, **unit-level batch vector recall** (supporting local or dedicated remote embedding endpoints with query-embedding caching), and **dependency-graph propagation / bounded local closure (PPR)** in parallel — accurately surfacing lore even through aliases, metaphors, or indirect references.
- **AI RP retrieval planner (auxiliary API)**: optionally pairs a fast auxiliary LLM to plan targeted multi-step lookups from recent dialogue, governed by **dynamic time budgets, conditional cancellation rollback, and live retrieval status indicators** to balance recall quality with low latency.
- **Level-of-Detail (LoD) & token budget control**: dynamically balances concise briefs against full entry text under token budgets, handling polarity/exclusion edges, core constant-entry visibility, and active-rule guidance to minimize wasted context tokens.

**Empirical benchmark (`world_compiler_eval --airp-e2e`, 14-turn double-blind end-to-end AI RP evaluation, `deepseek-flash` + `Qwen3-Embedding-8B`, position-swapped pairwise judge):**

| Metric | Legacy Keyword Injection | Smart World Info Compiler |
|---|---:|---:|
| Pairwise double-blind wins (0 errors / 0 timeouts) | 4 wins | **9 wins** (1 tie) |
| Retrieval knowledge delivery (`CtxMark`) | 15/17 (88.2%) | **17/17 (100.0%)** |
| Writer fact & rule execution (`WrtMark`) | 7/12 (58.3%) | **10/12 (83.3%, +25.0pp)** |
| Avg. World Info tokens injected / turn (`AvgWITok`) | 2,167 tok | **525 tok (−75.8%)** |
| Cross-turn memory & query-embedding cache | — | **10/12 turns hit** (continuation latency 4.4s → **2.7s**, −38.4%) |

> Note: In the 17-scenario multi-hop live suite (`--multihop-live`), structured judge accuracy reached **17/17 (100%)** with 0 context leaks, and cache-hit local hybrid retrieval averaged **~20 ms**. Enabling an auxiliary planner adds planning-call tokens on very small lorebooks; the biggest gains show on **multi-hop linked lore** and **medium-to-large lorebooks (thousands of entries)**.

## Architecture at a Glance

The Rust backend is a Clean Architecture Cargo workspace (`src-tauri/crates/`):

- **Rust host application & composition root**: Tauri host, command dispatch layer, and dependency composition root
- `tt-application` · `tt-ports` · `tt-domain` · `tt-contracts`: use cases, ports, domain models, and cross-crate contracts
- `tt-adapter-*`: concrete adapters for SQLite storage, smart world info compilation and hybrid retrieval, HTTP, media, sync, extensions, and tokenization

The frontend combines the SillyTavern frontend ecosystem with a modular Tauri injection layer (`src/tauri/main/`), communicating with the Rust backend through the frontend host platform ABI bridge layer. See [docs/BackendStructure.md](docs/BackendStructure.md) and [docs/FrontendGuide.md](docs/FrontendGuide.md) for details.

<details>
<summary><b>🛠 Build from Source & Development</b> (prerequisites · common commands · Tauri Pilot · portable builds · FasTools)</summary>

**Prerequisites**: Rust stable (edition 2024) · Node.js 22.13+ · pnpm 11 · Tauri CLI

```bash
git clone https://github.com/exynos967/LumenTavern.git
cd LumenTavern
pnpm install
```

**Common commands**:

```bash
pnpm run check         # frontend guardrails/types/contracts + Rust dev check
pnpm run web:build     # build frontend bundles (Rspack)
pnpm run tauri:dev     # desktop dev mode
pnpm run tauri:build   # build desktop installers
pnpm run android:dev   # Android dev mode
pnpm run ios:dev       # iOS dev mode
```

**Tauri Pilot (UI development with AI agents)**

The project includes the development-only [Tauri Pilot](https://github.com/mpiton/tauri-pilot) plugin and capability. It lets an AI agent inspect and operate the WebView on desktop, Android, and the iOS Simulator through accessibility snapshots. The standard development and release commands do not enable it.

```bash
cargo install tauri-pilot-cli  # only needed once
pnpm run tauri:dev:pilot       # desktop
pnpm run android:dev:pilot     # Android; forward the socket first, see docs/AndroidDevelopment.md
pnpm run ios:dev:pilot         # iOS Simulator
```

After the app starts, use another terminal for the basic workflow:

```bash
tauri-pilot ping
tauri-pilot snapshot -i
tauri-pilot click @e3          # use a ref from the current snapshot
tauri-pilot diff -i
tauri-pilot logs --level error
```

Take a snapshot before interacting and perform one action at a time. Use `wait` after asynchronous updates and prefer `assert` for verification. An MCP-capable agent can register `tauri-pilot mcp` as a stdio server.

**Portable builds**: run `pnpm run tauri:build:portable` (outputs to `release/`); place a `portable.flag` file alongside the executable to enable portable runtime mode.

**FasTools**: the recommended toolkit for development and deployment debugging. Build with `pnpm run fastools:build`, run with `pnpm run fastools:run`.

Platform details: [docs/AndroidDevelopment.md](docs/AndroidDevelopment.md) and [docs/iOSDevelopment.md](docs/iOSDevelopment.md).

</details>

## Documentation

- [docs/FrontendGuide.md](docs/FrontendGuide.md): frontend architecture and extension guide
- [docs/FrontendHostContract.md](docs/FrontendHostContract.md): public host-layer contract
- [docs/BackendStructure.md](docs/BackendStructure.md): backend Clean Architecture and crate boundaries
- [docs/CurrentState/](docs/CurrentState/README.md): implementation status of shipped modules

## Contributing

Issues and PRs are welcome! Please read [CONTRIBUTING.md](CONTRIBUTING.md) first, and target the `dev` branch unless it is an urgent fix.

## Acknowledgements & License

Special thanks to the open-source project [TauriTavern](https://github.com/Darkatse/TauriTavern) for its foundational work, as well as [SillyTavern](https://github.com/SillyTavern/SillyTavern), [Tauri](https://tauri.app/), and ecosystem projects [Cocktail](https://github.com/Lianues/cocktail), [Tavern-Helper](https://github.com/N0VI028/JS-Slash-Runner), [LittleWhiteBox](https://github.com/RT15548/LittleWhiteBox), and [MikTik](https://github.com/Darkatse/MikTik).

Released under [AGPL-3.0](LICENSE) (same license family as SillyTavern).

<p align="center"><sub><em>Made with love and care ❤️ — LumenTavern</em></sub></p>
