function decodeFrames(frames) {
    const decoder = new TextDecoder();
    return frames.map(frame => decoder.decode(frame, { stream: true })).join('') + decoder.decode();
}

/**
 * Create invoke handlers for a `begin/append/finish/abort_<prefix>_commit` byte-commit session.
 */
export function createByteCommitHandlers(prefix, onFinish) {
    const sessions = new Map();
    let nextId = 1;

    return {
        [`begin_${prefix}_commit`]: (args) => {
            const sessionId = `${prefix}-${nextId++}`;
            sessions.set(sessionId, { metadata: args ?? {}, frames: [] });
            return { sessionId, maxFrameBytes: 1024 * 1024 };
        },
        [`append_${prefix}_commit_chunk`]: (data, options) => {
            const sessionId = options?.headers?.['session-id'];
            const session = sessions.get(sessionId);
            if (!session) throw new Error(`Unknown ${prefix} commit session: ${sessionId}`);
            const bytes = data instanceof Uint8Array ? data : new Uint8Array(data);
            session.frames.push(bytes);
            return session.frames.reduce((sum, frame) => sum + frame.byteLength, 0);
        },
        [`finish_${prefix}_commit`]: (args) => {
            const session = sessions.get(args.sessionId);
            sessions.delete(args.sessionId);
            return onFinish({ metadata: session?.metadata ?? {}, text: decodeFrames(session?.frames ?? []) });
        },
        [`abort_${prefix}_commit`]: (args) => {
            sessions.delete(args?.sessionId);
        },
    };
}

/**
 * Intercept selected Tauri IPC commands on `targetWindow.__TAURI__.core.invoke`
 * while forwarding all other commands to the existing invoke transport.
 */
export function stubWindowInvoke(targetWindow, handlers) {
    const previous = targetWindow.__TAURI__.core.invoke;
    targetWindow.__TAURI__.core.invoke = async (command, args, options) => {
        if (Object.prototype.hasOwnProperty.call(handlers, command)) {
            return handlers[command](args, options);
        }
        return previous(command, args, options);
    };
    return () => {
        targetWindow.__TAURI__.core.invoke = previous;
    };
}
