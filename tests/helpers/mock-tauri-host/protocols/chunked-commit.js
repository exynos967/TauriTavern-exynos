import { BYTE_HEADERS } from '/tauri/main/kernel/byte-protocol.js';

function readCommitDomainHeader(options) {
    const headers = options?.headers;
    if (!headers || typeof headers !== 'object') {
        return '';
    }
    const exact = headers[BYTE_HEADERS.commitDomain];
    if (typeof exact === 'string' && exact.trim()) {
        return exact.trim();
    }
    const target = BYTE_HEADERS.commitDomain.toLowerCase();
    for (const [key, value] of Object.entries(headers)) {
        if (key.toLowerCase() === target && typeof value === 'string' && value.trim()) {
            return value.trim();
        }
    }
    return '';
}

function resolveDomainHandler(domains, domain, command) {
    const normalized = typeof domain === 'string' ? domain.trim() : '';
    if (!normalized) {
        throw { BadRequest: `${command} requires a commit domain` };
    }
    const handler = Object.hasOwn(domains, normalized) ? domains[normalized] : undefined;
    if (!handler) {
        throw { Unsupported: `Mock Tauri host does not support ${command} for domain: ${normalized}` };
    }
    return handler;
}

/**
 * Unified dispatcher for the 4 `chunked_commit` Tauri commands, routing each call
 * to the matching domain handler (`chat`, `settings`, `world_info`, `extension_store`).
 */
export function createChunkedCommitCommands(domains) {
    return {
        begin_chunked_commit: ({ request } = {}) => {
            const handler = resolveDomainHandler(domains, request?.domain, 'begin_chunked_commit');
            return handler.begin(request);
        },
        append_chunked_commit_chunk: (body, options) => {
            const domain = readCommitDomainHeader(options);
            const handler = resolveDomainHandler(domains, domain, 'append_chunked_commit_chunk');
            return handler.append(body, options);
        },
        finish_chunked_commit: ({ request } = {}) => {
            const handler = resolveDomainHandler(domains, request?.domain, 'finish_chunked_commit');
            return handler.finish(request);
        },
        abort_chunked_commit: ({ request } = {}) => {
            const handler = resolveDomainHandler(domains, request?.domain, 'abort_chunked_commit');
            return handler.abort(request);
        },
    };
}
