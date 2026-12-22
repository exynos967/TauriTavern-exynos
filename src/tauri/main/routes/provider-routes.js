import { postJson } from './route-helpers.js';

export function registerProviderRoutes(router, context) {
    const ids = providers => providers.map(provider => provider.id);
    const args = body => ({ dto: { model: String(body.model || '') } });
    const handlers = {
        'openrouter/models/providers': async body => ids(await context.safeInvoke('get_openrouter_model_providers', args(body))),
        'openrouter/credits': () => context.safeInvoke('get_openrouter_credits'),
        'nanogpt/models/providers': async body => {
            const result = await context.safeInvoke('get_nanogpt_model_providers', args(body));
            return { supportsProviderSelection: result.supportsProviderSelection, providers: ids(result.providers) };
        },
        'nanogpt/credits': () => context.safeInvoke('get_nanogpt_credits'),
    };
    postJson(router, '/api/', handlers);
    postJson(router, '/api/providers/', handlers);
}
