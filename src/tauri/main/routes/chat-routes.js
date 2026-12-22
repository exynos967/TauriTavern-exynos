import {
    clearActiveChatRevision,
    rebindActiveChatRevisionTarget,
    reconcileActiveChatRevision,
} from '../../../scripts/tauri/chat/commit.js';
import { saveCharacterChatPayload, saveGroupChatPayload } from '../../../scripts/tauri/chat/transport.js';
import * as ipc from '../../../scripts/tauri/ipc/chat-ops-ipc.js';
import { extractErrorText } from '../../../scripts/util/command-error-utils.js';
import { postJson } from './route-helpers.js';

export function registerChatRoutes(router, context, { jsonResponse }) {
    const deps = { context };

    async function characterTarget(body) {
        const characterId = await context.resolveCharacterId({
            avatar: body.avatar_url,
            fallbackName: body.ch_name || body.character_name,
        });
        const fileName = context.stripJsonl(body.file_name || body.chatfile || body.file || '');
        return characterId && fileName.trim() ? { kind: 'character', characterId, fileName } : null;
    }

    function groupTarget(body) {
        const chatId = context.stripJsonl(String(body.id ?? ''));
        return chatId.trim() ? { kind: 'group', chatId } : null;
    }

    async function renameAndReconcile(body) {
        const result = await ipc.renameCharacterChatFile(body, deps);
        const oldFileName = context.stripJsonl(body.original_file || body.old_file_name || '');
        const newFileName = context.stripJsonl(result?.sanitizedFileName || body.renamed_file || body.new_file_name || '');
        if (oldFileName.trim() && newFileName.trim()) {
            if (body.is_group) {
                rebindActiveChatRevisionTarget(
                    { kind: 'group', chatId: oldFileName },
                    { kind: 'group', chatId: newFileName },
                );
            } else {
                const characterId = await context.resolveCharacterId({ avatar: body.avatar_url });
                if (characterId) {
                    rebindActiveChatRevisionTarget(
                        { kind: 'character', characterId, fileName: oldFileName },
                        { kind: 'character', characterId, fileName: newFileName },
                    );
                }
            }
        }
        return result;
    }

    postJson(router, '/api/chats/', {
        delete: async body => {
            const result = await ipc.deleteCharacterChatFile(body, deps);
            const target = await characterTarget(body);
            if (target) clearActiveChatRevision(target);
            return result;
        },
        rename: body => renameAndReconcile(body),
        search: body => ipc.searchCharacterChats(body, deps),
        recent: body => ipc.getRecentChats(body, deps),
        import: body => ipc.importCharacterChatFromForm(body, deps),
        export: body => ipc.exportChatPayload(body, deps),
        'group/info': body => ipc.getGroupChatInfo(body, deps),
        'group/delete': async body => {
            const result = await ipc.deleteGroupChatFile(body, deps);
            const target = groupTarget(body);
            if (target) clearActiveChatRevision(target);
            return result;
        },
        'group/rename': body => renameAndReconcile({ ...body, is_group: true }),
        'group/search': body => {
            const group_id = body.group_id || body.id;
            if (!group_id) return jsonResponse({ error: 'Invalid group id' }, 400);
            return ipc.searchCharacterChats({ ...body, group_id }, deps);
        },
        'group/recent': async body => {
            const entries = await ipc.getRecentChats({ ...body, max: undefined }, deps);
            const groupId = body.group_id || body.id;
            const groups = entries.filter(entry => entry.group && (!groupId || entry.group === String(groupId)));
            return body.max == null ? groups : groups.slice(0, Math.max(0, Number(body.max)));
        },
        'group/import': body => ipc.importGroupChatFromForm(body, deps),
    });

    function registerPayload(prefix, resolveTarget) {
        postJson(router, prefix, {
            get: async body => {
                const target = await resolveTarget(body);
                if (!target) return jsonResponse({ error: 'Invalid chat payload request' }, 400);
                const allowNotFound = Boolean(body.allow_not_found ?? body.allowNotFound);
                const rid = await context.invokeTransport('open_chat_payload_json', { target, allowNotFound });
                return rid === null ? [] : new Response(context.createByteStream(rid), {
                    headers: { 'Content-Type': 'application/json' },
                });
            },
            save: async body => {
                const target = await resolveTarget(body);
                if (!target || !Array.isArray(body.chat)) return jsonResponse({ error: 'Invalid chat payload' }, 400);
                const options = {
                    payload: body.chat, force: Boolean(body.force), commitReason: body.commit_reason,
                    expectedRevision: Number.isSafeInteger(body.expected_revision) ? body.expected_revision : undefined,
                    useActiveSessionRevision: false,
                };
                let saved;
                try {
                    if (target.kind === 'group') {
                        saved = await saveGroupChatPayload({ ...options, id: target.chatId });
                    } else {
                        saved = await saveCharacterChatPayload({
                            ...options, characterName: target.characterId, avatarUrl: body.avatar_url, fileName: target.fileName,
                        });
                    }
                } catch (error) {
                    if (error?.code === 'integrity') return jsonResponse({ error: 'integrity' }, 400);
                    if (error?.code === 'conflict') return jsonResponse({ error: 'conflict', details: extractErrorText(error) }, 409);
                    throw error;
                }
                reconcileActiveChatRevision(target, saved?.revision);
                return { ok: true };
            },
        });
    }
    registerPayload('/api/chats/', characterTarget);
    registerPayload('/api/chats/group/', groupTarget);
}
