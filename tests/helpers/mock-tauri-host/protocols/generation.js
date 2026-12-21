import { commandErrorForStatus } from '/scripts/util/command-error-utils.js';

export function createGenerationCommands({ json, request }, settings) {
    const sessions = new Map();
    function get(id) {
        const value = sessions.get(id);
        if (!value) throw { NotFound: `Unknown generation stream: ${id}` };
        return value;
    }
    async function pull(session) {
        if (session.status !== 'running') return { events: [], status: session.status };
        try {
            const { value, done } = await session.reader.read();
            if (session.status === 'cancelled') return { events: [], status: 'cancelled' };
            const seq = ++session.seq;
            if (done || value.data === '[DONE]') {
                session.status = 'done';
                return { events: [{ type: 'done', seq }], status: 'done' };
            }
            return { events: [{ type: 'chunk', seq, data: value.data }], status: 'running' };
        } catch (error) {
            session.status = 'error';
            return { events: [{ type: 'error', seq: ++session.seq, message: String(error) }], status: 'error' };
        }
    }
    async function start(streamId, url, dto) {
        const { default: EventSourceStream } = await import('/scripts/sse-stream.js');
        if (sessions.has(streamId)) throw { Conflict: `Generation stream already exists: ${streamId}` };
        const { body } = request(url, JSON.stringify(dto));
        if (body === null || typeof body === 'string') throw new Error('Streaming generation requires a ReadableStream body');
        const reader = body.pipeThrough(new EventSourceStream()).getReader();
        sessions.set(streamId, { reader, seq: 0, cursor: -1, status: 'running', batch: undefined });
    }
    async function close(id) {
        const session = sessions.get(id);
        if (!session) return;
        sessions.delete(id);
        session.status = 'cancelled';
        await session.reader.cancel();
    }
    return {
        chat_history_generation_started: () => undefined,
        chat_history_generation_finished: () => undefined,
        get_generation_notification_state: async () => ({
            enabled: Boolean((await settings.get()).generation_notifications_enabled),
            backgroundShowsProgressUi: false,
        }),
        get_notification_permission_state: () => 'denied',
        get_chat_completions_status: ({ dto }) => json('/api/backends/chat-completions/status', dto),
        generate_chat_completion: ({ dto }) => json('/api/backends/chat-completions/generate', dto),
        start_chat_completion_stream: ({ streamId, dto }) => start(streamId, '/api/backends/chat-completions/generate', dto),
        get_text_completions_status: ({ dto }) => {
            const response = request('/api/backends/text-completions/status', JSON.stringify(dto));
            if (typeof response.body !== 'string') {
                throw new Error('POST /api/backends/text-completions/status: expected a JSON response');
            }
            const { result, data } = JSON.parse(response.body);
            const supports_tokenization = new Headers(response.headers).get('x-supports-tokenization') === 'true';
            return { result, data, supports_tokenization };
        },
        get_text_completions_props: ({ dto }) => json('/api/backends/text-completions/props', dto),
        generate_text_completion: ({ dto }) => {
            const completion = json('/api/backends/text-completions/generate', dto);
            if (completion?.error === true) {
                const message = typeof completion.response === 'string' ? completion.response.trim() : '';
                throw commandErrorForStatus(completion.status, message || 'Text completion generation failed');
            }
            return completion;
        },
        start_text_completion_stream: ({ streamId, dto }) => start(streamId, '/api/backends/text-completions/generate', dto),
        read_generation_stream: ({ streamId, afterSeq }) => {
            const session = get(streamId);
            if (afterSeq === session.cursor) return session.batch;
            if (afterSeq !== session.seq) throw { BadRequest: `Invalid generation cursor: ${afterSeq}` };
            session.cursor = afterSeq;
            return session.batch = pull(session);
        },
        close_generation_stream: ({ streamId }) => close(streamId),
        cancel_generation: () => undefined,
    };
}
