import assert from 'node:assert/strict';
import test from 'node:test';

import { getSillyTavernLocale } from '../src/tauri/main/adapters/st/sillytavern-i18n.js';
import {
    expectCharacter,
    stageUrlContent,
    takeUrlContent,
} from '../src/tauri/main/services/files/url-content.js';

function createChunkedStream(chunks) {
    let index = 0;
    return new ReadableStream({
        pull(controller) {
            if (index >= chunks.length) {
                controller.close();
                return;
            }
            controller.enqueue(chunks[index++]);
        },
    });
}

test('stageUrlContent and takeUrlContent read staged character and lorebook bytes and clean up', async () => {
    for (const { url, staged, chunks, expectedText, expectedType } of [
        {
            url: 'https://files.catbox.moe/0f3a.json',
            staged: { path: '/cache/content/0f3a.json', name: '角色 卡.json', kind: 'character' },
            chunks: [new TextEncoder().encode('{"spec":'), new TextEncoder().encode('"chara_card_v2"}')],
            expectedText: '{"spec":"chara_card_v2"}',
            expectedType: 'application/json',
        },
        {
            url: 'lorebooks/bartleby/example-lorebook',
            staged: { path: '/cache/content/9b1c.json', name: 'example-lorebook.json', kind: 'lorebook' },
            chunks: [new TextEncoder().encode('{"entries":{}}')],
            expectedText: '{"entries":{}}',
            expectedType: 'application/json',
        },
    ]) {
        const calls = [];
        const discarded = [];
        const safeInvoke = async (command, args) => {
            calls.push({ command, args });
            return command === 'open_staged_file' ? 9 : staged;
        };

        const content = await stageUrlContent(safeInvoke, url);
        assert.deepEqual(content, staged);

        const { bytes, type } = await takeUrlContent({
            safeInvoke,
            adoptStagedFile: filePath => ({ filePath, cleanup: async () => { discarded.push(filePath); } }),
            createByteStream: rid => {
                assert.equal(rid, 9);
                return createChunkedStream(chunks);
            },
        }, content);

        assert.equal(type, expectedType, url);
        assert.ok(bytes instanceof ArrayBuffer, url);
        assert.equal(new TextDecoder().decode(bytes), expectedText, url);
        assert.deepEqual(calls, [
            { command: 'stage_content_from_url', args: { url, locale: getSillyTavernLocale() } },
            { command: 'open_staged_file', args: { path: staged.path } },
        ], url);
        assert.deepEqual(discarded, [staged.path], url);
    }
});

test('expectCharacter validates content kind and takeUrlContent releases staged files on read error', async () => {
    const character = { path: '/cache/content/card.png', name: 'card.png', kind: 'character' };
    assert.equal(expectCharacter(character), character);
    assert.throws(
        () => expectCharacter({ path: '/cache/content/book.json', name: 'book.json', kind: 'lorebook' }),
        /Expected character content, received: lorebook/,
    );

    const discarded = [];
    await assert.rejects(
        () => takeUrlContent({
            safeInvoke: async () => 17,
            adoptStagedFile: filePath => ({ filePath, cleanup: async () => { discarded.push(filePath); } }),
            createByteStream: () => new ReadableStream({
                pull() {
                    throw new Error('stream read failed');
                },
            }),
        }, character),
        /stream read failed/,
    );
    assert.deepEqual(discarded, [character.path]);
});
