import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

const { load, startHost } = await createFrontend();
await startHost();
const { createAgentSessionsApi } = (await load('tauri/main/api/agent-sessions.js'));

test('Session send and compact route directly to Rust start_run without legacy prepare_run or frontend prompt assembly', async () => {
    const actions = [];
    const startedDtos = [];
    const sessions = createAgentSessionsApi({
        async safeInvoke(command, { request } = {}) {
            if (command !== 'agent_session_handle') {
                throw new Error(`Unexpected Session command: ${command}`);
            }
            actions.push(request?.action);
            switch (request?.action) {
                case 'load_profile':
                    return {
                        profile: {
                            model: {
                                mode: 'connectionRef',
                                connectionRef: 'session-connection',
                                modelId: 'test-model',
                            },
                        },
                    };
                case 'start_run':
                    startedDtos.push(request.dto);
                    return {
                        sessionId: request.dto.sessionId,
                        runId: `run_${startedDtos.length}`,
                        status: 'created',
                    };
                default:
                    throw new Error(`Unexpected legacy Session action: ${request?.action}`);
            }
        },
    });

    const sent = await sessions.send({ sessionId: 'session-native', text: 'Inspect work/.' });
    expect(sent.runId).toBe('run_1');
    const compacted = await sessions.compact({ sessionId: 'session-native' });
    expect(compacted.runId).toBe('run_2');

    expect(actions).toEqual(['load_profile', 'start_run', 'load_profile', 'start_run']);
    expect(startedDtos[0]).toEqual({
        sessionId: 'session-native',
        input: { kind: 'message', text: 'Inspect work/.' },
        profile: {
            model: {
                mode: 'connectionRef',
                connectionRef: 'session-connection',
                modelId: 'test-model',
            },
        },
        generationIntent: { source: 'session' },
    });
    expect(startedDtos[0]).not.toHaveProperty('promptSnapshot');
    expect(startedDtos[0]).not.toHaveProperty('promptAssemblyRequest');
    expect(startedDtos[1].input).toEqual({ kind: 'compaction' });
});
