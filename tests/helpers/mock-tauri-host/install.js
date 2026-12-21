import { createSettings } from './settings.js';
import { createReadCommands } from './commands/read.js';
import { createChatCommands } from './commands/chat.js';
import { createResources } from './protocols/resources.js';
import { createSettingsCommits } from './protocols/settings-commit.js';
import { createBackend } from './backend.js';
import { createChatCommits } from './protocols/chat-commit.js';
import { createWorldInfoCommits } from './protocols/world-info-commit.js';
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
    const commands = {
        ...createReadCommands(st, resources),
        ...createChatCommands(st, resources),
        ...resources.commands,
        ...createSettingsCommits(st),
        ...createChatCommits(st),
        ...createWorldInfoCommits(st),
        ...createWriteCommands(st),
        ...createGenerationCommands(st, settings),
        ...createExtensionCommands(st, fetchResource, loadDefaults),
        ...createExtensionStore(part('extensionStore'), resources),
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
        database_handle: ({ request }) => {
            if (request.type !== 'flushAll') return unsupported(`database_handle:${request.type}`);
            return null;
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
        world_info_engine_handle: ({ request }) => {
            switch (request?.action) {
                case 'get_book_meta': return { revision: 0 };
                case 'list_books':
                case 'list_entries':
                case 'list_catalog':
                case 'search':
                case 'read_entries':
                    return [];
                default:
                    return unsupported(`world_info_engine_handle:${request?.action}`);
            }
        },
    };
    const unsupported = (name) => { throw { Unsupported: `Mock Tauri host does not support ${name}` }; };
    let listenerId = 0;
    const listeners = new Map();
    let exited;
    let markExited = () => {};
    window.__TAURI__ = {
        core: {
            async invoke(command, args = {}, options = {}) {
                const handler = Object.hasOwn(commands, command) ? commands[command] : undefined;
                if (handler === undefined) return unsupported(command);
                return handler(args, options);
            },
            Channel: class {
                constructor(onmessage) { this.onmessage = onmessage; }
            },
            convertFileSrc: () => unsupported('core.convertFileSrc'),
        },
        event: {
            async listen(name, callback) {
                const id = ++listenerId;
                listeners.set(id, { name, callback });
                return () => { listeners.delete(id); };
            },
        },
        window: {
            getCurrentWindow: () => ({
                isFullscreen: async () => false,
                setFullscreen: async () => unsupported('window.setFullscreen'),
                destroy: async () => markExited(),
            }),
        },
    };
    function emit(name, payload) {
        for (const [id, listener] of listeners) {
            if (listener.name === name) listener.callback({ event: name, id, payload });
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
