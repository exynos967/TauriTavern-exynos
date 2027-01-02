const LAN_SYNC_DEVICE_ALIAS_STORAGE_PREFIX = 'tauritavern:lan_sync_device_alias:';
const TT_SYNC_SERVER_ALIAS_STORAGE_PREFIX = 'tauritavern:tt_sync_server_alias:';
const SYNC_DATASET_SELECTION_STORAGE_KEY = 'tauritavern:sync_dataset_selection';
const LEGACY_SYNC_DATASET_SELECTION_STORAGE_KEY = 'tauritavern:sync_v2_dataset_selection';
const MIGRATION_EXCLUDED_DATASET_IDS = new Set(['secrets.api_keys', 'backups']);
const UNRECOGNIZED_PAIR_URI_ERROR = 'Unrecognized pairing link. Expected lumentavern://lt-sync/pair or lumentavern://lan-sync/pair.';
const LEGACY_TT_SYNC_PAIR_URI_ERROR = 'Legacy TT-Sync pairing links (tauritavern://tt-sync/pair) are no longer supported. Please generate a new LT-Sync pairing link.';

const SYNC_TARGET_STORAGE_PREFIX = {
    lan: LAN_SYNC_DEVICE_ALIAS_STORAGE_PREFIX,
    tt: TT_SYNC_SERVER_ALIAS_STORAGE_PREFIX,
};

function storagePrefixForTarget(type) {
    const prefix = SYNC_TARGET_STORAGE_PREFIX[type];
    if (!prefix) {
        throw new Error(`Unsupported sync target type: ${type}`);
    }
    return prefix;
}

export function getSyncTargetAlias(type, id) {
    return localStorage.getItem(`${storagePrefixForTarget(type)}${id}`) || '';
}

export function setSyncTargetAlias(type, id, alias) {
    localStorage.setItem(`${storagePrefixForTarget(type)}${id}`, alias);
}

export function clearSyncTargetAlias(type, id) {
    localStorage.removeItem(`${storagePrefixForTarget(type)}${id}`);
}

export function createDefaultSyncDatasetSelection(catalog) {
    return {
        policy_version: Number(catalog?.policyVersion),
        dataset_ids: [...catalog.defaultDatasetIds],
    };
}

function persistSyncDatasetSelection(selection) {
    localStorage.setItem(SYNC_DATASET_SELECTION_STORAGE_KEY, JSON.stringify(selection));
    localStorage.removeItem(LEGACY_SYNC_DATASET_SELECTION_STORAGE_KEY);
    return selection;
}

function normalizeSyncDatasetSelection(selection, catalog) {
    const policyVersion = Number(selection?.policy_version);
    if (!Number.isInteger(policyVersion) || policyVersion !== Number(catalog?.policyVersion)) {
        throw new Error('Stored sync content selection has an unsupported policy version');
    }

    const supported = new Set(catalog.supportedDatasetIds);
    const datasetIds = [];
    const seen = new Set();
    for (const id of selection?.dataset_ids || []) {
        const value = String(id || '').trim();
        if (!value || seen.has(value)) {
            continue;
        }
        if (!supported.has(value)) {
            throw new Error(`Stored sync content selection contains unsupported dataset: ${value}`);
        }
        seen.add(value);
        datasetIds.push(value);
    }

    if (datasetIds.length === 0) {
        throw new Error('Stored sync content selection is empty');
    }

    return {
        policy_version: policyVersion,
        dataset_ids: datasetIds,
    };
}

function migrateSyncDatasetSelection(selection, catalog) {
    const supported = new Set(catalog.supportedDatasetIds);
    const migrated = [];
    const seen = new Set();

    for (const id of selection?.dataset_ids || []) {
        const value = String(id || '').trim();
        if (!value || seen.has(value) || !supported.has(value) || MIGRATION_EXCLUDED_DATASET_IDS.has(value)) {
            continue;
        }
        seen.add(value);
        migrated.push(value);
    }

    if (migrated.length === 0) {
        return null;
    }

    return {
        policy_version: Number(catalog?.policyVersion),
        dataset_ids: migrated,
    };
}

function recoverDefaultSyncDatasetSelection(catalog, reason, error) {
    if (error !== undefined) {
        console.warn(reason, error);
    } else {
        console.warn(reason);
    }
    return persistSyncDatasetSelection(createDefaultSyncDatasetSelection(catalog));
}

export function getSyncDatasetSelection(catalog) {
    for (const key of [SYNC_DATASET_SELECTION_STORAGE_KEY, LEGACY_SYNC_DATASET_SELECTION_STORAGE_KEY]) {
        const raw = localStorage.getItem(key);
        if (!raw) {
            continue;
        }

        let parsed;
        try {
            parsed = JSON.parse(raw);
        } catch (error) {
            return recoverDefaultSyncDatasetSelection(
                catalog,
                'Stored sync content selection could not be parsed; resetting to defaults.',
                error,
            );
        }

        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
            return recoverDefaultSyncDatasetSelection(
                catalog,
                'Stored sync content selection has an unexpected format; resetting to defaults.',
            );
        }

        const storedPolicyVersion = Number(parsed.policy_version);
        const currentPolicyVersion = Number(catalog?.policyVersion);

        if (Number.isInteger(storedPolicyVersion) && storedPolicyVersion === currentPolicyVersion) {
            try {
                return persistSyncDatasetSelection(normalizeSyncDatasetSelection(parsed, catalog));
            } catch (error) {
                return recoverDefaultSyncDatasetSelection(
                    catalog,
                    'Stored sync content selection is invalid; resetting to defaults.',
                    error,
                );
            }
        }

        if (Number.isInteger(storedPolicyVersion) && Array.isArray(parsed.dataset_ids)) {
            const migrated = migrateSyncDatasetSelection(parsed, catalog);
            if (migrated) {
                console.warn(
                    `Migrated stored sync content selection from policy v${storedPolicyVersion} to v${currentPolicyVersion}.`,
                );
                return persistSyncDatasetSelection(migrated);
            }
        }

        return recoverDefaultSyncDatasetSelection(
            catalog,
            `Stored sync content selection (policy v${parsed.policy_version}) had no compatible datasets for policy v${currentPolicyVersion}; resetting to defaults.`,
        );
    }

    return createDefaultSyncDatasetSelection(catalog);
}

export function setSyncDatasetSelection(selection, catalog) {
    const normalized = normalizeSyncDatasetSelection(selection, catalog);
    return persistSyncDatasetSelection(normalized);
}

export function parseLanSyncPairUri(pairUri, tr = (key) => key) {
    const parsed = new URL(String(pairUri || '').trim());
    if (parsed.protocol.toLowerCase() !== 'lumentavern:') {
        throw new Error(tr('Pair URI must start with lumentavern://'));
    }

    const host = parsed.hostname.toLowerCase();
    const path = parsed.pathname.toLowerCase();
    if (host !== 'lan-sync' || path !== '/pair') {
        throw new Error(tr('Pair URI is not a LAN Sync pairing link'));
    }

    const version = parsed.searchParams.get('v') || '';
    if (version !== '2') {
        throw new Error(tr('LAN Sync Pair URI must be v=2'));
    }

    const baseUrl = parsed.searchParams.get('url') || '';
    if (!baseUrl) {
        throw new Error(tr('Pair URI missing url'));
    }

    const spki = parsed.searchParams.get('spki') || '';
    if (!spki) {
        throw new Error(tr('Pair URI missing spki'));
    }

    const deviceId = parsed.searchParams.get('device_id') || null;
    return { baseUrl, spki, deviceId };
}

export function classifySyncPairUri(pairUri, tr = (key) => key) {
    const trimmed = String(pairUri || '').trim();
    let parsed;
    try {
        parsed = new URL(trimmed);
    } catch {
        throw new Error(tr(UNRECOGNIZED_PAIR_URI_ERROR));
    }

    const protocol = parsed.protocol.toLowerCase();
    const hostname = parsed.hostname.toLowerCase();
    const pathname = parsed.pathname.toLowerCase();

    if (protocol === 'lumentavern:' && hostname === 'lt-sync' && pathname === '/pair') {
        return { kind: 'lt-sync', uri: trimmed };
    }

    if (protocol === 'lumentavern:' && hostname === 'lan-sync' && pathname === '/pair') {
        parseLanSyncPairUri(trimmed, tr);
        return { kind: 'lan-sync', uri: trimmed };
    }

    if (protocol === 'tauritavern:' && hostname === 'tt-sync' && pathname === '/pair') {
        throw new Error(tr(LEGACY_TT_SYNC_PAIR_URI_ERROR));
    }

    throw new Error(tr(UNRECOGNIZED_PAIR_URI_ERROR));
}
