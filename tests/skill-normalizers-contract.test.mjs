import assert from 'node:assert/strict';
import test from 'node:test';

import {
    normalizeConflictStrategy,
    normalizeOptionalNonNegativeInteger,
    normalizeSkillImportInput,
    normalizeSkillInlineFile,
    normalizeSkillInstallRequest,
    normalizeSkillMoveRequest,
    normalizeSkillScope,
    normalizeSkillScopeFilter,
    normalizeSkillScopeRetargetRequest,
    toSkillImportCommandInput,
} from '../src/tauri/main/api/skill-normalizers.js';

test('normalizeSkillInlineFile enforces encoding whitelist, string content, and non-negative integer sizeBytes', () => {
    assert.deepEqual(
        normalizeSkillInlineFile({ path: ' SKILL.md ', content: '# Skill' }),
        { path: 'SKILL.md', encoding: 'utf8', content: '# Skill' },
    );
    assert.deepEqual(
        normalizeSkillInlineFile({ path: 'doc.txt', encoding: ' UTF-8 ', content: '' }),
        { path: 'doc.txt', encoding: 'utf-8', content: '' },
    );
    assert.deepEqual(
        normalizeSkillInlineFile({
            path: 'bin/data.bin',
            encoding: ' BASE64 ',
            content: 'AQID',
            mediaType: ' application/octet-stream ',
            sizeBytes: 0,
            sha256: ' deadbeef ',
        }),
        {
            path: 'bin/data.bin',
            encoding: 'base64',
            content: 'AQID',
            mediaType: 'application/octet-stream',
            sizeBytes: 0,
            sha256: 'deadbeef',
        },
    );

    // Optional empty/blank metadata omitted
    const minimal = normalizeSkillInlineFile({
        path: 'a.md',
        encoding: 'utf8',
        content: 'ok',
        mediaType: '   ',
        sizeBytes: null,
        sha256: '',
    });
    assert.deepEqual(minimal, { path: 'a.md', encoding: 'utf8', content: 'ok' });

    // Rejects encodings outside utf8 / utf-8 / base64
    for (const badEncoding of ['utf16', 'latin1', 'ascii', 'hex', 'binary']) {
        assert.throws(
            () => normalizeSkillInlineFile({ path: 'a.md', encoding: badEncoding, content: 'x' }),
            /Unsupported skill file encoding/,
            `encoding=${badEncoding}`,
        );
    }

    // Rejects non-string content
    for (const badContent of [null, undefined, 123, true, {}, []]) {
        assert.throws(
            () => normalizeSkillInlineFile({ path: 'a.md', content: badContent }),
            /skill file content must be a string/,
        );
    }

    // Rejects negative, fractional, or non-finite sizeBytes
    for (const badSize of [-1, -100, 1.5, Number.NaN, Number.POSITIVE_INFINITY, 'abc']) {
        assert.throws(
            () => normalizeSkillInlineFile({ path: 'a.md', content: 'x', sizeBytes: badSize }),
            /sizeBytes must be a non-negative integer/,
        );
        assert.throws(
            () => normalizeOptionalNonNegativeInteger(badSize, 'count'),
            /count must be a non-negative integer/,
        );
    }

    assert.equal(normalizeOptionalNonNegativeInteger(undefined, 'count'), undefined);
    assert.equal(normalizeOptionalNonNegativeInteger(null, 'count'), undefined);
    assert.equal(normalizeOptionalNonNegativeInteger(42, 'count'), 42);

    assert.throws(() => normalizeSkillInlineFile(null), /skill inline file must be an object/);
    assert.throws(() => normalizeSkillInlineFile([]), /skill inline file must be an object/);
    assert.throws(() => normalizeSkillInlineFile({ path: '   ', content: 'x' }), /skill file path is required/);
});

test('normalizeSkillImportInput and toSkillImportCommandInput validate kinds and map archiveBase64/skillRoot to snake_case', () => {
    const inlineInput = normalizeSkillImportInput({
        kind: 'inlineFiles',
        files: [{ path: 'SKILL.md', content: 'body' }],
    });
    assert.deepEqual(inlineInput, {
        kind: 'inlineFiles',
        files: [{ path: 'SKILL.md', encoding: 'utf8', content: 'body' }],
        source: {},
    });
    assert.deepEqual(toSkillImportCommandInput(inlineInput), inlineInput);

    // directory with camelCase skillRoot -> skill_root in command input
    const dirInput = normalizeSkillImportInput({
        kind: 'directory',
        path: ' /skills/my-skill ',
        skillRoot: ' nested/root ',
        source: { kind: 'local' },
    });
    assert.deepEqual(dirInput, {
        kind: 'directory',
        path: '/skills/my-skill',
        skillRoot: 'nested/root',
        source: { kind: 'local' },
    });
    assert.deepEqual(toSkillImportCommandInput(dirInput), {
        kind: 'directory',
        path: '/skills/my-skill',
        skill_root: 'nested/root',
        source: { kind: 'local' },
    });

    // archiveFile accepts snake_case skill_root alias too
    const archiveFileInput = normalizeSkillImportInput({
        kind: 'archiveFile',
        path: '/tmp/skill.ttskill',
        skill_root: 'sub',
    });
    assert.equal(archiveFileInput.skillRoot, 'sub');
    assert.deepEqual(toSkillImportCommandInput(archiveFileInput), {
        kind: 'archiveFile',
        path: '/tmp/skill.ttskill',
        skill_root: 'sub',
        source: {},
    });

    // archiveBase64 maps fileName/contentBase64 to file_name/content_base64 and preserves optional sha256
    const archiveB64 = normalizeSkillImportInput({
        kind: 'archiveBase64',
        fileName: ' demo.ttskill ',
        contentBase64: ' UEsDBBQ= ',
        sha256: ' abc123 ',
        source: { kind: 'preset', id: 'p1' },
    });
    assert.deepEqual(toSkillImportCommandInput(archiveB64), {
        kind: 'archiveBase64',
        file_name: 'demo.ttskill',
        content_base64: 'UEsDBBQ=',
        sha256: 'abc123',
        source: { kind: 'preset', id: 'p1' },
    });

    const archiveB64NoHash = normalizeSkillImportInput({
        kind: 'archiveBase64',
        fileName: 'demo.ttskill',
        contentBase64: 'UEsDBBQ=',
    });
    assert.deepEqual(toSkillImportCommandInput(archiveB64NoHash), {
        kind: 'archiveBase64',
        file_name: 'demo.ttskill',
        content_base64: 'UEsDBBQ=',
        source: {},
    });

    // Rejections
    assert.throws(
        () => normalizeSkillImportInput({ kind: 'inlineFiles', files: [] }),
        /requires at least one file/,
    );
    assert.throws(
        () => normalizeSkillImportInput({ kind: 'inlineFiles', files: [{ path: 'a', content: 'b' }], source: [] }),
        /source must be an object/,
    );
    assert.throws(
        () => normalizeSkillImportInput({ kind: 'remoteUrl', url: 'https://example.com' }),
        /Unsupported skill import kind: remoteUrl/,
    );
    assert.throws(
        () => normalizeSkillImportInput({ kind: 'archiveBase64', fileName: 'x.zip', contentBase64: '' }),
        /contentBase64 is required/,
    );
});

test('normalizeConflictStrategy, normalizeSkillScope, and normalizeSkillScopeFilter validate all 6 SkillScope kinds and reject unknown values', () => {
    assert.equal(normalizeConflictStrategy(undefined), undefined);
    assert.equal(normalizeConflictStrategy(null), undefined);
    assert.equal(normalizeConflictStrategy(' skip '), 'skip');
    assert.equal(normalizeConflictStrategy('replace'), 'replace');
    for (const badStrategy of ['overwrite', 'merge', 'SKIP', '']) {
        assert.throws(() => normalizeConflictStrategy(badStrategy));
    }

    // All 5 concrete SkillScope kinds
    assert.deepEqual(normalizeSkillScope({ kind: 'global' }), { kind: 'global' });
    assert.deepEqual(normalizeSkillScope({ kind: 'builtin' }), { kind: 'builtin' });
    assert.deepEqual(
        normalizeSkillScope({ kind: 'preset', apiId: ' openai ', name: ' Default ' }),
        { kind: 'preset', apiId: 'openai', name: 'Default' },
    );
    assert.deepEqual(
        normalizeSkillScope({ kind: 'preset', api_id: 'claude', name: 'Main' }),
        { kind: 'preset', apiId: 'claude', name: 'Main' },
    );
    assert.deepEqual(
        normalizeSkillScope({ kind: 'profile', profileId: 'writer' }),
        { kind: 'profile', profileId: 'writer' },
    );
    assert.deepEqual(
        normalizeSkillScope({ kind: 'profile', profile_id: 'reviewer' }),
        { kind: 'profile', profileId: 'reviewer' },
    );
    assert.deepEqual(
        normalizeSkillScope({ kind: 'character', characterId: 'Alice' }),
        { kind: 'character', characterId: 'Alice' },
    );
    assert.deepEqual(
        normalizeSkillScope({ kind: 'character', character_id: 'Bob' }),
        { kind: 'character', characterId: 'Bob' },
    );

    // 6th kind ('all') is accepted by normalizeSkillScopeFilter, rejected by normalizeSkillScope
    assert.deepEqual(normalizeSkillScopeFilter({ kind: 'all' }), { kind: 'all' });
    assert.deepEqual(normalizeSkillScopeFilter({ kind: 'global' }), { kind: 'global' });
    assert.equal(normalizeSkillScopeFilter(null), undefined);
    assert.equal(normalizeSkillScope(undefined), undefined);

    assert.throws(() => normalizeSkillScope({ kind: 'all' }), /Unsupported Skill scope kind: all/);
    assert.throws(() => normalizeSkillScope({ kind: 'session' }), /Unsupported Skill scope kind: session/);
    assert.throws(() => normalizeSkillScopeFilter({ kind: 'workspace' }), /Unsupported Skill scope kind: workspace/);
    assert.throws(() => normalizeSkillScope({ kind: 'preset', apiId: 'openai' }), /scope\.name is required/);
    assert.throws(() => normalizeSkillScope({ kind: 'profile' }), /scope\.profileId is required/);
    assert.throws(() => normalizeSkillScope({ kind: 'character' }), /scope\.characterId is required/);
    assert.throws(() => normalizeSkillScope('global'), /scope must be an object/);
});

test('normalizeSkillInstallRequest, normalizeSkillMoveRequest, and normalizeSkillScopeRetargetRequest normalize snake_case aliases and required scopes', () => {
    assert.deepEqual(
        normalizeSkillInstallRequest({
            input: {
                kind: 'archiveBase64',
                fileName: 'pack.ttskill',
                contentBase64: 'AAAA',
            },
            conflictStrategy: 'replace',
            target_scope: { kind: 'character', character_id: 'Alice' },
        }),
        {
            input: {
                kind: 'archiveBase64',
                file_name: 'pack.ttskill',
                content_base64: 'AAAA',
                source: {},
            },
            conflictStrategy: 'replace',
            targetScope: { kind: 'character', characterId: 'Alice' },
        },
    );

    assert.deepEqual(
        normalizeSkillMoveRequest({
            name: ' my-skill ',
            from_scope: { kind: 'global' },
            to_scope: { kind: 'profile', profile_id: 'editor' },
            conflictStrategy: 'skip',
        }),
        {
            name: 'my-skill',
            fromScope: { kind: 'global' },
            toScope: { kind: 'profile', profileId: 'editor' },
            conflictStrategy: 'skip',
        },
    );
    assert.throws(
        () => normalizeSkillMoveRequest({ name: 'x', fromScope: { kind: 'global' } }),
        /fromScope and toScope are required/,
    );

    assert.deepEqual(
        normalizeSkillScopeRetargetRequest({
            from_scope: { kind: 'preset', api_id: 'openai', name: 'Old' },
            to_scope: { kind: 'preset', api_id: 'openai', name: 'New' },
        }),
        {
            fromScope: { kind: 'preset', apiId: 'openai', name: 'Old' },
            toScope: { kind: 'preset', apiId: 'openai', name: 'New' },
        },
    );
    assert.throws(
        () => normalizeSkillScopeRetargetRequest({ fromScope: { kind: 'global' } }),
        /fromScope and toScope are required/,
    );
});
