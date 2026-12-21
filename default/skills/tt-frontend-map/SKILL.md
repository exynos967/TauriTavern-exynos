---
name: tt-frontend-map
description: Where TauriTavern's Phase 4 Native React 19 Shell frontend code lives and how to read it from inside the app — the layers (Native Shell SPA, TavernHelper isolated sandbox and scoped script runtime, minimal Tauri host helpers), which file implements which feature, and the store, command bus and IPC entry points. Read it to find how something works in code or where a behavior comes from.
license: AGPL-3.0
---

# TauriTavern frontend map

The code served to the WebView is the TauriTavern Native React 19 Shell and its minimal host runtime modules.

## Reading the running code

- **Fetching runtime JS.** Non-bundled host runtime files under `src/` are served as static assets. For example, `await (await fetch('/tauri-bridge.js')).text()` returns the bridge module as run by the WebView.
- **Missing paths.** In the installed app, an unknown path falls back to `/index.html` with status 200 rather than 404. Check that a fetched `.js` module does not start with `<!DOCTYPE`.
- **Bundled code is minified.** Rspack produces only two bundles in Phase 4; inspect their sources in the repository instead of the minified output:
  - `/dist/lib.react.bundle.js` is built from `/lib-bundle-react.js` (shared React 19 runtime).
  - `/scripts/tauri/ui/native-shell/dist/native-shell.bundle.js` and `/scripts/tauri/ui/native-shell/dist/native-shell.bundle.css` are built from `/scripts/tauri/ui/native-shell/index.tsx` and `/scripts/tauri/ui/native-shell/native-shell.css`.
- **Types.** `/types.d.ts` declares the shared Tauri host, TavernHelper, script, and agent tool types.
- **What actually reached the model.** The Rust backend is not readable from the page. For a request's final payload, check the Request Inspector / LLM API log (tt-troubleshooting skill).

## Layers

- **SPA entry document**:
  - `/index.html` boots `#tt-native-root` and loads `/scripts/tauri/ui/native-shell/dist/native-shell.bundle.js` and `/scripts/tauri/ui/native-shell/dist/native-shell.bundle.css`.
- **Native React 19 Shell**, in `/scripts/tauri/ui/native-shell/`:
  - `/scripts/tauri/ui/native-shell/index.tsx` and `/scripts/tauri/ui/native-shell/NativeShellApp.tsx` mount the shell, wire the store, IPC client, command bus, and runtime host.
  - `/scripts/tauri/ui/native-shell/ipc/` (`client.ts`, `bridgeAdapter.ts`, `mappers.ts`, `streamDrain.ts`) owns typed Tauri IPC calls and streaming drains directly to Rust commands.
  - `/scripts/tauri/ui/native-shell/store/` (`shellStore.ts`, `generationController.ts`, `storeHelpers.ts`) owns single-source UI state, serialized chat mutations, and generation lifecycle.
  - `/scripts/tauri/ui/native-shell/commands/shellCommandBus.ts` exposes typed internal commands and registers first-party assistant tools (replacing legacy RPA).
  - `/scripts/tauri/ui/native-shell/runtime/` (`nativeRuntimeHost.ts`, `floorAdmission.ts`, `sandboxMirror.ts`) manages floor iframe admission, sandbox sync mirror snapshots, and headless scoped script hosting.
  - `/scripts/tauri/ui/native-shell/components/` holds all first-class workspaces (`ShellLayout.tsx`, `ChatWorkspace.tsx`, `RightInspectorPanel.tsx`, `WorldInfoWorkspace.tsx`, `PresetEjsWorkspace.tsx`, `ScriptManagerWorkspace.tsx`, `AgentMcpWorkspace.tsx`, `SettingsSyncWorkspace.tsx`).
- **Shared React UI & TavernHelper components**, in `/scripts/tauri/ui/`:
  - `/scripts/tauri/ui/mount.tsx` provides strict React 19 root mounting helpers.
  - `/scripts/tauri/ui/tavern-helper/TavernHelperSandboxFrame.tsx` and `/scripts/tauri/ui/tavern-helper/ScriptActionBar.tsx` render isolated floor interactive cards and native script action buttons.
- **Minimal Tauri host runtime**, in `/tauri-bridge.js`, `/scripts/util/command-error-utils.js`, and `/tauri/main/`:
  - `/tauri-bridge.js` is the single frontend boundary to Tauri `invoke`, `listen`, `Channel`, and window/opener helpers.
  - `/tauri/main/api/` (`agent-tools.js`, `api-helpers.js`, `tavern-helper.js`, `tavern-helper-worldbook-scripts.js`) implements host RPC adapters for assistant tools and TavernHelper.
  - `/tauri/main/services/tavern-helper/` (`sandbox-host-controller.js`, `sandbox-rpc-dispatch.js`, `sandbox-prelude.js`, `scoped-script-runtime.js`, `protocol.js`, `offline-libs.js`, `mirror-projection.js`) implements the isolated iframe `MessagePort` protocol, offline sandbox libraries, local sync mirror, and headless scoped script runtime.
  - `/tauri/main/services/ai/` (`generation-stream.js`, `ai-error-presenter.js`), `/tauri/main/kernel/` (`upstream-failure.js`, `abort-error.js`, `random-id.js`), and `/tauri/main/binary-utils.js` provide streaming, cancellation, error formatting, and binary utilities.
- **What the backend does**: the tt-docs skill. Architecture details and host behavior are documented in `references/FrontendGuide.md` in the tt-docs skill.

## Features

`references/features.md` maps each feature (chat & generation, world info, presets & EJS, floor cards & scoped scripts, agent & MCP, settings & sync, theming & command bus) to its exact files and key symbols. Read it before searching the code.

## Entry points

- **Shell boot**: `mountNativeShellApp` in `/scripts/tauri/ui/native-shell/index.tsx` mounts `NativeShellApp` from `/scripts/tauri/ui/native-shell/NativeShellApp.tsx`.
- **Store & mutations**: `createNativeShellStore` in `/scripts/tauri/ui/native-shell/store/shellStore.ts` drives all UI state via `useSyncExternalStore`.
- **Typed command bus**: `createNativeShellCommandBus` and `registerNativeShellAssistantTools` in `/scripts/tauri/ui/native-shell/commands/shellCommandBus.ts`.
- **Runtime host & sandbox**: `createNativeRuntimeHost` in `/scripts/tauri/ui/native-shell/runtime/nativeRuntimeHost.ts` wires `/tauri/main/services/tavern-helper/scoped-script-runtime.js` and `/tauri/main/api/agent-tools.js`.
- **Tauri IPC bridge**: `invoke`, `listen`, and `createChannel` in `/tauri-bridge.js`, wrapped by `createNativeShellClient` in `/scripts/tauri/ui/native-shell/ipc/client.ts`.
