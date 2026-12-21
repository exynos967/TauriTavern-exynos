export function createExtensionCommands({ json }, fetchResource, loadDefaults) {
    async function readTemplate(path) {
        const response = await fetchResource(path);
        if (!response.ok) throw new Error(`Cannot read frontend template ${path}: ${response.status}`);
        return response.text();
    }
    return {
        get_extensions: () => json('/api/extensions/discover', undefined, 'GET').map(extension => ({
            name: extension.name, extension_type: extension.type.charAt(0).toUpperCase() + extension.type.slice(1),
        })),
        read_frontend_template: ({ name }) => readTemplate(`/scripts/templates/${name}`),
        read_frontend_extension_template: ({ extension, name }) => readTemplate(`/scripts/extensions/${extension}/${name}.html`),
        agent_profile_handle: async ({ request }) => {
            if (request?.action === 'list_profiles') {
                return structuredClone((await loadDefaults()).agentProfiles);
            }
            throw { Unsupported: `Mock Tauri host does not support agent_profile_handle:${request?.action}` };
        },
        list_skills: () => [],
        register_agent_extension_tool: () => undefined,
        unregister_agent_extension_tool: () => true,
        list_sprites: ({ dto }) => json(`/api/sprites/get?name=${encodeURIComponent(dto.name)}`, undefined, 'GET'),
    };
}
