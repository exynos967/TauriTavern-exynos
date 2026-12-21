# Feature map

Each feature lists the Phase 4 Native React 19 Shell files and minimal Tauri host runtime modules that implement it, along with the main symbols to search for.

## Chat, branch state & generation

- **Virtualized chat workspace**: `/scripts/tauri/ui/native-shell/components/ChatWorkspace.tsx` renders messages using `@tanstack/virtual-core`, swipe controls, floor sandbox frames, and the script action bar.
- **Generation lifecycle & streaming**:
  - `/scripts/tauri/ui/native-shell/store/generationController.ts` orchestrates chat send, continue, regenerate, stop, and branch state refresh.
  - `/scripts/tauri/ui/native-shell/ipc/streamDrain.ts` drains Tauri streaming channels into store updates.
  - `/tauri/main/services/ai/generation-stream.js` and `/tauri/main/services/ai/ai-error-presenter.js` handle stream framing and user-facing error presentation.
  - `/tauri/main/kernel/upstream-failure.js`, `/tauri/main/kernel/abort-error.js`, and `/scripts/util/command-error-utils.js` normalize cancellation and Rust command errors.
- **State store & serialized floor mutations**:
  - `/scripts/tauri/ui/native-shell/store/shellStore.ts` (`createNativeShellStore`, `runSerializedChatMutation`) and `/scripts/tauri/ui/native-shell/store/storeHelpers.ts`.
  - `/scripts/tauri/ui/native-shell/ipc/client.ts` (`createNativeShellClient`, `createBridgeAdapter`) and `/scripts/tauri/ui/native-shell/ipc/mappers.ts`.

## Floor interactive cards & scoped scripts (TavernHelper)

- **Floor sandbox component**: `/scripts/tauri/ui/tavern-helper/TavernHelperSandboxFrame.tsx` mounts isolated `sandbox="allow-scripts"` iframes with `MessagePort` handshake.
- **Floor admission & sync mirror**:
  - `/scripts/tauri/ui/native-shell/runtime/floorAdmission.ts` (`FloorRuntimeAdmission`) enforces bounded LRU active iframe slots and pinned floors.
  - `/scripts/tauri/ui/native-shell/runtime/sandboxMirror.ts` (`buildCanonicalSandboxMirror`) prepares canonical variable and script snapshots for sandboxes.
  - `/scripts/tauri/ui/native-shell/runtime/nativeRuntimeHost.ts` (`createNativeRuntimeHost`) manages scoped script lifecycle and runtime status.
- **Host sandbox & script runtime**:
  - `/tauri/main/services/tavern-helper/sandbox-host-controller.js` and `/tauri/main/services/tavern-helper/sandbox-rpc-dispatch.js` handle host-side `MessagePort` RPC and mirror broadcast.
  - `/tauri/main/services/tavern-helper/sandbox-prelude.js`, `/tauri/main/services/tavern-helper/protocol.js`, `/tauri/main/services/tavern-helper/offline-libs.js`, and `/tauri/main/services/tavern-helper/mirror-projection.js` implement the sandbox prelude, local sync mirror, and offline `_`/`YAML`/`zod`/`$`/`DOMPurify` runtime.
  - `/tauri/main/services/tavern-helper/scoped-script-runtime.js` executes `global` / `preset` / `character` headless scripts with SHA-256 approval gating.
  - `/tauri/main/api/tavern-helper.js` and `/tauri/main/api/tavern-helper-worldbook-scripts.js` bridge TavernHelper variable, worldbook, script, and message RPCs to Rust.
- **Script manager & native action bar**:
  - `/scripts/tauri/ui/native-shell/components/ScriptManagerWorkspace.tsx` manages script scopes, hash approvals, and button visibility.
  - `/scripts/tauri/ui/tavern-helper/ScriptActionBar.tsx` renders native script shortcut buttons.

## World info (Lorebook)

- **Workspace UI**: `/scripts/tauri/ui/native-shell/components/WorldInfoWorkspace.tsx` manages SQLite single-entry lorebooks and keyword / FTS / vector / graph search modes.
- **IPC & mapping**: `/scripts/tauri/ui/native-shell/ipc/client.ts` and `/scripts/tauri/ui/native-shell/ipc/mappers.ts`.
- **Backend contract**: see `references/API/WorldInfo.md` in the tt-docs skill.

## Presets, Prompt Manager & EJS preview

- **Workspace UI**: `/scripts/tauri/ui/native-shell/components/PresetEjsWorkspace.tsx` edits SQLite presets, prompt entries, and runs live Rust QuickJS EJS + context compiler previews.
- **IPC & store**: `/scripts/tauri/ui/native-shell/ipc/client.ts` and `/scripts/tauri/ui/native-shell/store/shellStore.ts`.

## Agent, in-app assistant & MCP

- **First-class Agent & MCP workspace**: `/scripts/tauri/ui/native-shell/components/AgentMcpWorkspace.tsx` manages Agent profiles, sessions, Skills, and MCP server connections/tool tests.
- **Right inspector panel**: `/scripts/tauri/ui/native-shell/components/RightInspectorPanel.tsx` hosts the Assistant, live variable State, and Provenance tabs.
- **Typed assistant tools**:
  - `/scripts/tauri/ui/native-shell/commands/shellCommandBus.ts` (`createNativeShellCommandBus`, `registerNativeShellAssistantTools`) validates and executes structured app commands.
  - `/tauri/main/api/agent-tools.js` (`createAgentToolsApi`) registers and dispatches frontend assistant tools over Tauri IPC.
- **Backend contract**: see `references/API/Agent.md` and `references/API/MCP.md` in the tt-docs skill.

## Settings, Sync & platform bridge

- **Workspace UI**: `/scripts/tauri/ui/native-shell/components/SettingsSyncWorkspace.tsx` configures TauriTavern performance/interface settings, LAN/TT-Sync, and runtime diagnostics.
- **Tauri IPC bridge**: `/tauri-bridge.js` (`invoke`, `listen`, `createChannel`, `getTauriTavernSettings`, `updateTauriTavernSettings`, `getRuntimePaths`, `pickDataRoot`, `openExternalUrl`).
- **Binary helpers & IDs**: `/tauri/main/binary-utils.js`, `/tauri/main/api/api-helpers.js`, and `/tauri/main/kernel/random-id.js`.

## Layout, styling & shared UI primitives

- **Shell layout**: `/scripts/tauri/ui/native-shell/components/ShellLayout.tsx` and `/scripts/tauri/ui/native-shell/NativeShellApp.tsx`.
- **Stylesheets**: `/scripts/tauri/ui/native-shell/native-shell.css`, `/scripts/tauri/ui/native-shell/styles/tokens.css`, `/scripts/tauri/ui/native-shell/styles/layout.css`, and `/scripts/tauri/ui/native-shell/styles/workspaces.css`.
- **Shared mounting & types**: `/scripts/tauri/ui/mount.tsx`, `/scripts/tauri/ui/native-shell/types.ts`, and `/scripts/tauri/ui/native-shell/clientTypes.ts`.
