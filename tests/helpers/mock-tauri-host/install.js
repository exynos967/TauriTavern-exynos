import { createSettings } from './settings.js';
import { createReadCommands } from './commands/read.js';
import { createChatCommands, createChatRevisionState } from './commands/chat.js';
import { createResources } from './protocols/resources.js';
import { createChunkedCommitCommands } from './protocols/chunked-commit.js';
import {
    createSettingsChunkedCommitDomain,
    createSettingsCommits,
    handleChatStateGlobalVariables,
} from './protocols/settings-commit.js';
import { createBackend } from './backend.js';
import { createChatChunkedCommitDomain, createChatCommits } from './protocols/chat-commit.js';
import {
    createWorldInfoChunkedCommitDomain,
    createWorldInfoEngineHandler,
    createWorldInfoState,
} from './protocols/world-info-commit.js';
import { createWriteCommands } from './commands/write.js';
import { createGenerationCommands } from './protocols/generation.js';
import { createExtensionCommands } from './commands/extensions.js';
import { createExtensionStore } from './protocols/extension-store.js';
import { createMcpCommands } from './commands/mcp.js';
import { TAURI_GRACEFUL_EXIT_EVENT } from '/tauri/main/services/lifecycle/lifecycle-flush-service.js';

/** Test-only in-browser mock Tauri host for webview DOM tests and perf benchmarks. */
export function installMockTauriHost({ identity, backend, store }) {
    Object.defineProperty(window, '__TAURITAVERN_HOST__', { value: Object.freeze({ ...identity }) });
    const fetchResource = window.fetch.bind(window);
    let defaults;
    function loadDefaults() {
        return defaults ??= fetchResource(new URL('./default-state.json', import.meta.url)).then(async response => {
            if (!response.ok) throw new Error(`Cannot load mock Tauri host defaults: ${response.status}`);
            return response.json();
        });
    }
    const part = name => ({
        load: () => store.load()?.[name] ?? null,
        save: value => store.save({ ...store.load(), [name]: value }),
    });
    const settings = createSettings(part('settings'), async () => (await loadDefaults()).settings);
    const st = createBackend(backend);
    const resources = createResources();
    const chatRevisions = createChatRevisionState();
    const worldInfoState = createWorldInfoState(st);
    const extensionStore = createExtensionStore(part('extensionStore'), resources);
    const commands = {
        ...createReadCommands(st, resources, worldInfoState),
        ...createChatCommands(st, resources, chatRevisions),
        ...resources.commands,
        ...createChunkedCommitCommands({
            settings: createSettingsChunkedCommitDomain(st),
            chat: createChatChunkedCommitDomain(st, chatRevisions),
            world_info: createWorldInfoChunkedCommitDomain(st, worldInfoState),
            extension_store: extensionStore.chunkedCommit,
        }),
        ...createSettingsCommits(st),
        ...createChatCommits(st, chatRevisions),
        ...createWriteCommands(st),
        ...createGenerationCommands(st, settings),
        ...createExtensionCommands(st, fetchResource, loadDefaults),
        ...extensionStore.commands,
        ...createMcpCommands(part('mcpServers')),
        wait_for_backend_ready: () => undefined,
        backend_error_bridge_ready: () => [],
        get_safe_mode_prompt: () => null,
        get_tauritavern_settings: settings.get,
        update_tauritavern_settings: ({ dto }) => settings.update(dto),
        get_window_snapshot: () => null,
        devlog_handle: ({ request }) => {
            if (request?.action === 'append_frontend_logs') return undefined;
            return unsupported(`devlog_handle:${request?.action}`);
        },
        tavern_helper_handle: ({ request }) => {
            switch (request?.action) {
                case 'get_context_snapshot':
                    return {
                        revision: 0,
                        chat: [],
                        characters: [],
                        chatMetadata: {},
                        variables: {},
                        globalVariables: {},
                        presetVariables: {},
                        characterVariables: {},
                        messageVariables: {},
                        latestMessageVariables: {},
                        worldbookNames: [],
                        globalWorldbookNames: [],
                        charWorldbooks: { primary: null, additional: [] },
                        chatWorldbookName: null,
                    };
                case 'list_scope_scripts':
                case 'list_active_scripts':
                case 'get_lorebook_names':
                case 'get_global_worldbook_names':
                case 'get_lorebook_entries':
                case 'get_chat_messages':
                case 'get_tavern_regexes':
                case 'export_scope_scripts':
                    return [];
                case 'get_char_lorebooks':
                    return { primary: null, additional: [] };
                case 'get_chat_worldbook_name':
                    return null;
                case 'get_last_message_id':
                    return { lastMessageId: -1 };
                case 'get_variables':
                    return {
                        scope: request?.option?.scope ?? 'chat',
                        scopeKey: '',
                        revision: 0,
                        variables: {},
                    };
                default:
                    return unsupported(`tavern_helper_handle:${request?.action}`);
            }
        },
        chat_state_handle: ({ request }) => {
            const handled = handleChatStateGlobalVariables(st, request);
            if (handled !== undefined) return handled;
            return unsupported(`chat_state_handle:${request?.action}`);
        },
        world_info_engine_handle: createWorldInfoEngineHandler(st, worldInfoState),
    };
    const unsupported = (name) => { throw { Unsupported: `Mock Tauri host does not support ${name}` }; };
    let callbackId = 0;
    const callbacks = new Map();
    const transformCallback = (callback, once = false) => {
        const id = ++callbackId;
        callbacks.set(id, (data) => {
            if (once) callbacks.delete(id);
            return callback?.(data);
        });
        return id;
    };
    const unregisterCallback = (id) => {
        callbacks.delete(id);
    };
    const runCallback = (id, data) => {
        callbacks.get(id)?.(data);
    };

    let listenerId = 0;
    const listeners = new Map();
    let exited;
    let markExited = () => {};
    Object.assign(commands, {
        'plugin:event|listen': ({ event, handler }) => {
            const id = ++listenerId;
            listeners.set(id, { name: event, handlerId: handler });
            return id;
        },
        'plugin:event|unlisten': ({ eventId }) => {
            const entry = listeners.get(eventId);
            if (entry) {
                listeners.delete(eventId);
                unregisterCallback(entry.handlerId);
            }
            return null;
        },
        'plugin:window|is_fullscreen': () => false,
        'plugin:window|set_fullscreen': () => unsupported('window.setFullscreen'),
        'plugin:window|inner_size': () => ({ width: 1280, height: 800 }),
        'plugin:window|outer_position': () => ({ x: 0, y: 0 }),
        'plugin:window|destroy': () => {
            markExited();
            return null;
        },
        'plugin:barcode-scanner|check_permissions': () => unsupported('barcode-scanner.check_permissions'),
        'plugin:barcode-scanner|request_permissions': () => unsupported('barcode-scanner.request_permissions'),
        'plugin:barcode-scanner|scan': () => unsupported('barcode-scanner.scan'),
        'plugin:barcode-scanner|cancel': () => unsupported('barcode-scanner.cancel'),
        'plugin:barcode-scanner|open_app_settings': () => unsupported('barcode-scanner.open_app_settings'),
    });
    window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
        unregisterListener(_event, eventId) {
            const entry = listeners.get(eventId);
            if (entry) {
                listeners.delete(eventId);
                unregisterCallback(entry.handlerId);
            }
        },
    };
    window.__TAURI_INTERNALS__ = {
        async invoke(command, args = {}, options = {}) {
            const handler = Object.hasOwn(commands, command) ? commands[command] : undefined;
            if (handler === undefined) return unsupported(command);
            return handler(args, options);
        },
        convertFileSrc: () => unsupported('core.convertFileSrc'),
        transformCallback,
        unregisterCallback,
        runCallback,
        callbacks,
        metadata: {
            currentWindow: { label: 'main' },
            currentWebview: { label: 'main' },
        },
    };
    function emit(name, payload) {
        for (const [id, listener] of Array.from(listeners.entries())) {
            if (listener.name === name) runCallback(listener.handlerId, { event: name, id, payload });
        }
    }
    return {
        emit,
        exit() {
            exited ??= new Promise(resolve => { markExited = resolve; });
            emit(TAURI_GRACEFUL_EXIT_EVENT, null);
            return exited;
        },
    };
}
