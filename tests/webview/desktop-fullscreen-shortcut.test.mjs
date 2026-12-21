import { expect, rs, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const {
    installDesktopFullscreenShortcut,
    leaveDesktopFullscreenForShutdown,
} = await importFrontend('tauri/main/adapters/window/desktop-fullscreen-shortcut.js');

const nextTask = () => new Promise(resolve => setTimeout(resolve, 0));
const keydown = init => new KeyboardEvent('keydown', { key: 'F11', cancelable: true, ...init });

test('F11 toggles native fullscreen and restores windowed geometry before shutdown', async () => {
    let fullscreen = false;
    let nextCbId = 1;
    let nextEventId = 1;
    const callbacks = new Map();
    const listeners = new Map();
    let resizeListener = null;
    let moveListener = null;
    const requestedStates = [];
    const windowedSize = { width: 1280, height: 800 };
    const windowedPosition = { x: 320, y: 109 };
    const unregisterEvent = (eventId) => {
        const entry = listeners.get(eventId);
        if (!entry) return;
        listeners.delete(eventId);
        callbacks.delete(entry.handlerId);
        if (entry.event === 'tauri://resize') resizeListener = null;
        if (entry.event === 'tauri://move') moveListener = null;
    };
    rs.stubGlobal('__TAURI__', undefined);
    rs.stubGlobal('__TAURI_EVENT_PLUGIN_INTERNALS__', {
        unregisterListener: (_event, eventId) => unregisterEvent(eventId),
    });
    rs.stubGlobal('__TAURI_INTERNALS__', {
        metadata: { currentWindow: { label: 'main' } },
        transformCallback: (cb) => {
            const id = nextCbId++;
            callbacks.set(id, cb);
            return id;
        },
        unregisterCallback: (id) => {
            callbacks.delete(id);
        },
        invoke: async (command, args) => {
            switch (command) {
                case 'plugin:window|is_fullscreen':
                    return fullscreen;
                case 'plugin:window|inner_size':
                    return fullscreen ? { width: 1920, height: 1080 } : windowedSize;
                case 'plugin:window|outer_position':
                    return fullscreen ? { x: 0, y: 0 } : windowedPosition;
                case 'plugin:window|set_fullscreen':
                    fullscreen = args.value;
                    requestedStates.push(args.value);
                    resizeListener?.({ event: 'tauri://resize', payload: fullscreen ? { width: 1920, height: 1080 } : windowedSize });
                    moveListener?.({ event: 'tauri://move', payload: fullscreen ? { x: 0, y: 0 } : windowedPosition });
                    return null;
                case 'plugin:event|listen': {
                    const eventId = nextEventId++;
                    const handler = callbacks.get(args.handler);
                    listeners.set(eventId, { event: args.event, handlerId: args.handler });
                    if (args.event === 'tauri://resize') resizeListener = handler;
                    if (args.event === 'tauri://move') moveListener = handler;
                    return eventId;
                }
                case 'plugin:event|unlisten':
                    unregisterEvent(args.eventId);
                    return null;
                default:
                    throw new Error(`Unexpected command: ${command}`);
            }
        },
    });

    installDesktopFullscreenShortcut(window);
    installDesktopFullscreenShortcut(window);

    expect(document.dispatchEvent(keydown())).toBe(false);
    await nextTask();
    expect(requestedStates).toEqual([true]);

    document.dispatchEvent(keydown());
    document.dispatchEvent(keydown());
    await nextTask();
    expect(requestedStates).toEqual([true, false, true]);

    const repeat = keydown({ repeat: true });
    expect(document.dispatchEvent(repeat)).toBe(false);
    expect(repeat.defaultPrevented).toBe(true);

    const modified = keydown({ ctrlKey: true });
    expect(document.dispatchEvent(modified)).toBe(true);
    expect(modified.defaultPrevented).toBe(false);
    expect(requestedStates).toEqual([true, false, true]);

    await leaveDesktopFullscreenForShutdown('visibilitychange:hidden');
    expect(fullscreen).toBe(true);
    await leaveDesktopFullscreenForShutdown('tauri:exit-requested');
    expect(fullscreen).toBe(false);
    expect(resizeListener).toBeNull();
    expect(moveListener).toBeNull();
    expect(requestedStates).toEqual([true, false, true, false]);
});
