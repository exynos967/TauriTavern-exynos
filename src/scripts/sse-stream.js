import { power_user } from './power-user.js';
import { delay } from './utils.js';

// Symbol for not primary swipe error
const NOT_PRIMARY = Symbol('not_primary_swipe');

// Look ahead only in the SSE parser, never in the per-character output queue.
const SMOOTH_LOOKAHEAD = 8;
const MAX_SMOOTH_LAG_MS = 80;

class SmoothPacer {
    pending = 0;
    finished = false;
    arrival = 0;
    characters = 0;
    interval = 16;
    nextAt = 0;
    lastYield = performance.now();
    /** @type {(() => void) | null} */
    wake = null;

    enqueue(event) {
        this.pending++;
        if (event.data === '[DONE]') this.finish();
        else if (this.pending > 1) this.wake?.();
        return { event, arrival: performance.now() };
    }

    begin(arrival) {
        this.pending--;
        // Estimate time per displayed character, not per provider packet. Cap the
        // sample before smoothing so a network stall doesn't slow down the next burst.
        if (this.characters) {
            const sample = (arrival - this.arrival) / this.characters;
            this.interval = (this.interval + Math.min(sample, 32)) / 2;
        }
        this.arrival = arrival;
        this.lastYield = Math.max(this.lastYield, arrival);
        this.characters = 0;
    }

    finish() {
        this.finished = true;
        this.wake?.();
    }

    async wait() {
        this.characters++;
        const now = performance.now();
        // Absolute deadlines include work already spent rendering and running plugins.
        const due = Math.min(this.nextAt, this.arrival + MAX_SMOOTH_LAG_MS);
        this.nextAt = Math.max(due, this.arrival) + this.interval;
        if (this.finished || this.pending > 1 || due <= now) {
            if (this.pending > 1) this.nextAt = 0;
            // Give input and paint a turn even while draining a large burst.
            if (now - this.lastYield < 8) return;
            await delay(0);
        } else {
            await new Promise(resolve => {
                const timer = setTimeout(resolve, due - now);
                this.wake = () => {
                    clearTimeout(timer);
                    resolve();
                };
            });
            this.wake = null;
        }
        this.lastYield = performance.now();
    }
}

/**
 * A stream which handles Server-Sent Events from a binary ReadableStream like you get from the fetch API.
 */
class EventSourceStream {
    /** @param {SmoothPacer} [pacer] */
    constructor(pacer) {
        // The public, non-smoothing constructor historically ignored all arguments.
        if (!(pacer instanceof SmoothPacer)) pacer = undefined;
        const decoder = new TextDecoderStream('utf-8');

        let streamBuffer = '';
        let lastEventId = '';

        function processChunk(controller) {
            // Events are separated by two newlines
            const events = streamBuffer.split(/\r\n\r\n|\r\r|\n\n/g);
            if (events.length === 0) return;

            // The leftover text to remain in the buffer is whatever doesn't have two newlines after it. If the buffer ended
            // with two newlines, this will be an empty string.
            streamBuffer = events.pop();

            for (const eventChunk of events) {
                let eventType = '';
                // Split up by single newlines.
                const lines = eventChunk.split(/\n|\r|\r\n/g);
                let eventData = '';
                for (const line of lines) {
                    const lineMatch = /([^:]+)(?:: ?(.*))?/.exec(line);
                    if (lineMatch) {
                        const field = lineMatch[1];
                        const value = lineMatch[2] || '';

                        switch (field) {
                            case 'event':
                                eventType = value;
                                break;
                            case 'data':
                                eventData += value;
                                eventData += '\n';
                                break;
                            case 'id':
                                // The ID field cannot contain null, per the spec
                                if (!value.includes('\0')) lastEventId = value;
                                break;
                            // We do nothing for the `delay` type, and other types are explicitly ignored
                        }
                    }
                }


                // https://html.spec.whatwg.org/multipage/server-sent-events.html#dispatchMessage
                // Skip the event if the data buffer is the empty string.
                if (eventData === '') continue;

                if (eventData[eventData.length - 1] === '\n') {
                    eventData = eventData.slice(0, -1);
                }

                // Trim the *last* trailing newline only.
                const event = new MessageEvent(eventType || 'message', { data: eventData, lastEventId });
                controller.enqueue(pacer ? pacer.enqueue(event) : event);
            }
        }

        const sseStream = new TransformStream({
            transform(chunk, controller) {
                streamBuffer += chunk;
                processChunk(controller);
            },
            flush() {
                pacer?.finish();
            },
        }, undefined, pacer ? { highWaterMark: SMOOTH_LOOKAHEAD } : undefined);

        decoder.readable.pipeThrough(sseStream);

        this.readable = sseStream.readable;
        this.writable = decoder.writable;
    }
}

/**
 * Parses the stream data and returns the parsed data and the chunk to be sent.
 * @param {object} json The JSON data.
 * @returns {AsyncGenerator<{data: object, chunk: string, reasoning?: boolean}>} The parsed data and the chunk to be sent.
 */
async function* parseStreamData(json) {
    if (typeof json.delta === 'object' && typeof json.delta.message === 'object' && ['tool-plan-delta', 'content-delta'].includes(json.type)) {
        // Cohere
        const text = json?.delta?.message?.content?.text ?? '';
        for (let i = 0; i < text.length; i++) {
            const str = json.delta.message.content.text[i];
            yield {
                data: { ...json, delta: { message: { content: { text: str } } } },
                chunk: str,
            };
        }
        return;
    } else if (typeof json.delta === 'object' && typeof json.delta.text === 'string') {
        // Claude
        if (json.delta.text.length > 0) {
            for (let i = 0; i < json.delta.text.length; i++) {
                const str = json.delta.text[i];
                yield {
                    data: { ...json, delta: { ...json.delta, text: str } },
                    chunk: str,
                };
            }
        }
        return;
    } else if (typeof json.delta === 'object' && typeof json.delta.thinking === 'string') {
        // Claude (reasoning content)
        if (json.delta.thinking.length > 0) {
            for (let i = 0; i < json.delta.thinking.length; i++) {
                const str = json.delta.thinking[i];
                yield {
                    data: { ...json, delta: { ...json.delta, thinking: str } },
                    chunk: str,
                    reasoning: true,
                };
            }
        }
        return;
    } else if (Array.isArray(json.candidates)) {
        // Google VertexAI / AI Studio
        for (let i = 0; i < json.candidates.length; i++) {
            const hasToolCalls = json?.candidates?.[0]?.content?.parts?.some(p => p?.functionCall);
            const hasInlineData = json?.candidates?.[0]?.content?.parts?.some(p => p?.inlineData);
            if (hasToolCalls || hasInlineData) {
                yield { data: json, chunk: '' };
                return;
            }
            if (typeof json.candidates[0].content === 'object' && Array.isArray(json.candidates[i].content.parts)) {
                const parts = json.candidates[i].content.parts;
                for (let j = 0; j < parts.length; j++) {
                    const part = parts[j];
                    if (typeof part.text === 'string') {
                        const chunkCount = part.text.length || (part.thoughtSignature ? 1 : 0);
                        const hasLaterTextPart = parts.slice(j + 1).some(nextPart =>
                            typeof nextPart.text === 'string'
                            && nextPart.text.length > 0
                            && Boolean(nextPart.thought) === Boolean(part.thought));
                        const primary = json.candidates[0];
                        const primaryPart = primary.content.parts[j];
                        if (chunkCount && !primaryPart) throw new Error('Missing primary candidate part');
                        for (let k = 0; k < chunkCount; k++) {
                            const isMetadataOnly = part.text.length === 0;
                            const isLastSymbol = k === chunkCount - 1;
                            const addNewline = !isMetadataOnly && hasLaterTextPart && isLastSymbol;
                            const str = (isMetadataOnly ? '' : part.text[k]) + (addNewline ? '\n\n' : '');
                            const content = { ...primary.content, parts: [{ ...primaryPart, text: str }] };
                            const candidates = [{ ...primary, content }];
                            const reasoning = part.thought ?? false;
                            yield {
                                data: { ...json, candidates },
                                chunk: str,
                                reasoning,
                            };
                        }
                    }
                }
            }
        }
        return;
    } else if (typeof json.token === 'string' && json.token.length > 0) {
        // NovelAI / KoboldCpp Classic
        for (let i = 0; i < json.token.length; i++) {
            const str = json.token[i];
            yield {
                data: { ...json, token: str },
                chunk: str,
            };
        }
        return;
    } else if (typeof json.content === 'string' && json.content.length > 0 && json.object !== 'chat.completion.chunk') {
        // llama.cpp?
        const isNotPrimary = json?.index > 0;
        if (isNotPrimary) {
            throw new Error('Not a primary swipe', { cause: NOT_PRIMARY });
        }
        for (let i = 0; i < json.content.length; i++) {
            const str = json.content[i];
            yield {
                data: { ...json, content: str },
                chunk: str,
            };
        }
        return;
    } else if (Array.isArray(json.choices)) {
        // OpenAI-likes and friends
        const isNotPrimary = json?.choices?.[0]?.index > 0;
        if (isNotPrimary || json.choices.length === 0) {
            throw new Error('Not a primary swipe', { cause: NOT_PRIMARY });
        }

        // Only the modified path needs copying. Each event is serialized before
        // the next yield, so unmodified metadata is never shared with consumers.
        const choice = json.choices[0];
        for (const field of ['text', 'thinking']) {
            const value = choice[field];
            if (typeof value !== 'string' || !value) continue;
            for (let j = 0; j < value.length; j++) {
                const chunk = value[j];
                const choices = [{ ...choice, [field]: chunk }];
                yield { data: { ...json, choices }, chunk, reasoning: field === 'thinking' };
            }
            return;
        }

        if (typeof choice.delta === 'object') {
            for (const field of ['text', 'reasoning_content', 'reasoning', 'content']) {
                const value = choice.delta[field];
                if (typeof value !== 'string' || !value) continue;
                const reasoning = field === 'reasoning_content' || field === 'reasoning';
                for (let j = 0; j < value.length; j++) {
                    const chunk = value[j];
                    const delta = { ...choice.delta, [field]: chunk };
                    // A mixed event delivers the accompanying answer exactly once.
                    if (reasoning && j < value.length - 1) delta.content = '';
                    const choices = [{ ...choice, delta }];
                    yield { data: { ...json, choices }, chunk, reasoning };
                }
                return;
            }

            const parts = choice.delta.content;
            const thoughts = Array.isArray(parts) && parts[0]?.thinking;
            const text = Array.isArray(thoughts) && thoughts[0]?.text;
            if (typeof text === 'string' && text) {
                for (let j = 0; j < text.length; j++) {
                    const chunk = text[j];
                    const thinking = thoughts.slice();
                    thinking[0] = { ...thinking[0], text: chunk };
                    const content = parts.slice();
                    content[0] = { ...content[0], thinking };
                    const choices = [{ ...choice, delta: { ...choice.delta, content } }];
                    yield { data: { ...json, choices }, chunk, reasoning: true };
                }
                return;
            }
        } else if (typeof choice.message?.content === 'string' && choice.message.content) {
            for (let j = 0; j < choice.message.content.length; j++) {
                const chunk = choice.message.content[j];
                const choices = [{ ...choice, message: { ...choice.message, content: chunk } }];
                yield { data: { ...json, choices }, chunk };
            }
            return;
        }
    }

    throw new Error('Unknown event data format');
}

/**
 * Like the default one, but multiplies the events by the number of letters in the event data.
 */
export class SmoothEventSourceStream extends EventSourceStream {
    constructor() {
        const pacer = new SmoothPacer();
        super(pacer);
        let cancelled = false;
        const source = this.readable.getReader();
        const stop = () => {
            cancelled = true;
            pacer.finish();
        };
        const events = smoothEvents();
        // Own cancellation directly: a pending transform may otherwise keep its timer
        // alive until the pause expires, even after the consumer has gone away.
        this.readable = new ReadableStream({
            start(controller) {
                source.closed.catch(error => {
                    stop();
                    controller.error(error);
                });
            },
            cancel(reason) {
                stop();
                return source.cancel(reason);
            },
            async pull(controller) {
                const { done, value } = await events.next();
                if (cancelled) return;
                if (done) controller.close();
                else controller.enqueue(value);
            },
        });

        async function* smoothEvents() {
            while (!cancelled) {
                const { done, value } = await source.read();
                if (done || cancelled) return;
                const { event, arrival } = value;
                pacer.begin(arrival);
                const data = event.data;
                try {
                    const hasFocus = document.hasFocus();

                    if (data === '[DONE]') {
                        yield event;
                        continue;
                    }

                    const json = JSON.parse(data);

                    if (!json) {
                        yield event;
                        continue;
                    }

                    // Gemini's secondary candidates are excluded from the displayed stream.
                    if (json.candidates?.[0]?.index > 0) continue;

                    let emitted = false;
                    for await (const parsed of parseStreamData(json)) {
                        if (hasFocus && parsed.chunk && !(power_user.smooth_streaming_no_think && parsed.reasoning)) {
                            await pacer.wait();
                        }
                        if (cancelled) return;
                        yield new MessageEvent(event.type, { data: JSON.stringify(parsed.data) });
                        emitted = true;
                    }
                    // Keep metadata-only events, such as Gemini's terminal usage snapshot.
                    if (!emitted) {
                        yield event;
                    }
                } catch (error) {
                    if (cancelled) return;
                    if (error instanceof Error && error.cause !== NOT_PRIMARY) {
                        console.debug('Smooth Streaming parsing error', error);
                    }
                    yield event;
                }
            }
        }
    }
}

export function getEventSourceStream() {
    if (power_user.smooth_streaming) {
        return new SmoothEventSourceStream();
    }

    return new EventSourceStream();
}

export default EventSourceStream;
