export function registerBootstrapRoutes(router, context, { ownedJsonResponse, jsonResponse }) {
    const respond = ownedJsonResponse ?? jsonResponse;
    router.post('/api/bootstrap', async () => {
        const snapshot = await context.safeInvoke('get_bootstrap_metadata');
        return respond({
            ...snapshot,
            characters: snapshot.characters.map(character => context.normalizeCharacter(character)),
        });
    });
}
