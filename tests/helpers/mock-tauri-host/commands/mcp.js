export function createMcpCommands(part) {
    const servers = () => part.load() ?? [];
    return {
        mcp_handle: ({ request }) => {
            if (request?.action === 'list_servers') {
                return { servers: structuredClone(servers()), storageIssues: [] };
            }
            if (request?.action === 'create_server') {
                const dto = request.dto;
                const server = {
                    id: crypto.randomUUID(), displayName: dto.displayName, endpoint: dto.endpoint, headers: dto.headers ?? {},
                    protocolVersion: dto.protocolVersion ?? 'auto', state: 'paused', toolPermissions: {}, toolDescriptionOverrides: {},
                };
                part.save([...servers(), server]);
                return structuredClone(server);
            }
            throw { Unsupported: `Mock Tauri host does not support mcp_handle:${request?.action}` };
        },
    };
}
