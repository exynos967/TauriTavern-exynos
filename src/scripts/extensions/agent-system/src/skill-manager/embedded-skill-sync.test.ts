import { expect, rs, test } from '@rstest/core';

import { EMBEDDED_SKILL_ARCHIVE_FORMAT, readEmbeddedSkillPackage } from '../embedded-asset-packages';
import { syncSkillWritePortability } from './embedded-skill-sync';

type TestCharacter = {
    name: string;
    avatar: string;
    data: {
        extensions: {
            tauritavern: {
                agentProfiles: { version: number; items: Array<{ profile: { id: string } }> };
                skills?: { items: Array<{ contentBase64: string }> };
            };
        };
    };
    json_data: string;
};

test('persisted embedded Skill items are fully validated before use', () => {
    expect(() => readEmbeddedSkillPackage({
        version: 1,
        items: [{
            bundleFormat: EMBEDDED_SKILL_ARCHIVE_FORMAT,
            skillName: 'writer',
            sourceScope: { kind: 'global' },
            sourceScopeLabel: 'Global',
            fileName: 'writer.zip',
            sha256: 'abc123',
        }],
    })).toThrow(/contentBase64/);
});

test('portable Skill sync writes character assets without edit-form coupling', async () => {
    const mergeCalls: Array<{ avatar: string; update: Record<string, unknown> }> = [];
    const character: TestCharacter = {
        name: 'Aurelia',
        avatar: 'Aurelia.png',
        data: {
            extensions: {
                tauritavern: {
                    agentProfiles: {
                        version: 1,
                        items: [{ profile: { id: 'stale-local-profile' } }],
                    },
                },
            },
        },
        json_data: JSON.stringify({
            data: {
                extensions: {
                    tauritavern: {
                        agentProfiles: {
                            version: 1,
                            items: [{ profile: { id: 'stale-local-profile' } }],
                        },
                    },
                },
            },
        }),
    };

    rs.stubGlobal('__TAURITAVERN__', {
        api: {
            characterCards: {
                mergeAttributes: (avatar: string, update: Record<string, unknown>) => {
                    mergeCalls.push({ avatar, update });
                    return Promise.resolve();
                },
            },
            skill: {
                export: () => Promise.resolve({
                    fileName: 'writer.zip',
                    contentBase64: 'UEsDBAo=',
                    sha256: 'abc123',
                }),
            },
        },
    });
    rs.stubGlobal('SillyTavern', {
        getContext: () => ({
            characters: [character],
            getRequestHeaders: () => ({ 'content-type': 'application/json' }),
        }),
    });

    await syncSkillWritePortability({
        scope: { kind: 'character', characterId: 'Aurelia' },
        name: 'writer',
    });

    expect(mergeCalls).toHaveLength(1);
    expect(mergeCalls[0]?.avatar).toBe('Aurelia.png');
    const tauriTavernPatch = nestedObject(mergeCalls[0]?.update, 'data', 'extensions', 'tauritavern');
    expect(Object.keys(tauriTavernPatch)).toEqual(['skills']);
    expect(character.data.extensions.tauritavern.skills?.items[0]?.contentBase64).toBe('UEsDBAo=');
    expect(character.data.extensions.tauritavern.agentProfiles.items[0]?.profile.id).toBe('stale-local-profile');
});

function nestedObject(source: unknown, ...path: string[]): Record<string, unknown> {
    let value = source;
    for (const key of path) {
        if (!plainObject(value)) throw new Error(`expected object at ${key}`);
        value = value[key];
    }
    if (!plainObject(value)) throw new Error('expected nested object');
    return value;
}

function plainObject(value: unknown): value is Record<string, unknown> {
    return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}
