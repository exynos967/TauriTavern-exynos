export function createResources() {
    const readers = new Map();
    let nextId = 0;
    function reader(rid) {
        const value = readers.get(rid);
        if (!value) throw new Error(`Unknown mock Tauri host resource: ${rid}`);
        return value;
    }
    return {
        open(bytes, chunkBytes) {
            const rid = ++nextId;
            readers.set(rid, { bytes, offset: 0, chunkBytes });
            return rid;
        },
        commands: {
            read_bytes: ({ rid }) => {
                const value = reader(rid);
                const chunk = value.bytes.slice(value.offset, value.offset + value.chunkBytes);
                value.offset += chunk.length;
                return chunk;
            },
            'plugin:resources|close': ({ rid }) => { reader(rid); readers.delete(rid); },
        },
    };
}
