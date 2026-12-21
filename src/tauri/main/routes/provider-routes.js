import { asObject, registerPostShims } from './route-helpers.js';

const providerIds = providers => providers.map(provider => provider.id);

export function registerProviderRoutes(router, context, responses) {
    registerPostShims(router, context, responses, [
        {
            path: '/api/openrouter/models/providers',
            command: 'get_openrouter_model_providers',
            args: ({ body }) => ({ dto: { model: String(asObject(body).model || '') } }),
            map: providerIds,
        },
        { path: '/api/openrouter/credits', command: 'get_openrouter_credits' },
        {
            path: '/api/nanogpt/models/providers',
            command: 'get_nanogpt_model_providers',
            args: ({ body }) => ({ dto: { model: String(asObject(body).model || '') } }),
            map: selection => ({
                supportsProviderSelection: selection.supportsProviderSelection,
                providers: providerIds(selection.providers),
            }),
        },
        { path: '/api/nanogpt/credits', command: 'get_nanogpt_credits' },
    ]);
}
