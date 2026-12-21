import { createByteCommits } from './byte-commit.js';

const READ_CHUNK_BYTES = 512 * 1024;

export function createExtensionStore(part, resources) {
    const commits = createByteCommits();
    const id = ({ namespace, table, key }, kind) => JSON.stringify([namespace, table ?? 'main', key, kind]);
    const entries = () => part.load() ?? {};
    return {
        open_extension_store_entry: ({ kind, ...entry }) => {
            const text = entries()[id(entry, kind)];
            if (text === undefined) return null;
            return { readerId: resources.open(new TextEncoder().encode(text), READ_CHUNK_BYTES), mimeType: 'application/json' };
        },
        begin_extension_store_commit: ({ operation, ...entry }) => {
            if (operation !== 'setJson') throw { Unsupported: `Mock Tauri host does not support extension store ${operation}` };
            return commits.begin({ id: id(entry, 'json') });
        },
        append_extension_store_commit_chunk: commits.append,
        finish_extension_store_commit: args => {
            const { metadata, text } = commits.finish(args);
            part.save({ ...entries(), [metadata.id]: text });
        },
        abort_extension_store_commit: commits.abort,
    };
}
