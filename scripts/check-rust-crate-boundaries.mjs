import fs from 'node:fs/promises';
import { realpathSync } from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const RUST_CRATES_ROOT = path.join(REPO_ROOT, 'src-tauri', 'crates');
const HOST_CRATE_ROOT = path.join(RUST_CRATES_ROOT, 'tauritavern');
const HOST_SRC_ROOT = path.join(HOST_CRATE_ROOT, 'src');
const WORKSPACE_MANIFEST = path.join(REPO_ROOT, 'src-tauri', 'Cargo.toml');
const DEPENDENCY_TREE_LABEL = 'all-features/all-targets';
const DEPENDENCY_TREE_ARGS = ['--all-features', '--target', 'all', '-e', 'normal,build,dev'];

export const RETIRED_WORKSPACE_PACKAGES = new Set([
    'tt-adapter-provider-http',
    'tt-adapter-triviumdb',
    'triviumdb',
]);

const DOMAIN_FORBIDDEN_PACKAGES = new Set([
    'async-trait',
    'axum',
    'bashkit',
    'image',
    'miktik',
    'reqwest',
    'rmcp',
    'rquickjs',
    'rusqlite',
    'tar',
    'tauri',
    'tauritavern',
    'tokio',
    'triviumdb',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-triviumdb',
    'ttsync-core',
    'zip',
]);

const DOMAIN_FORBIDDEN_SOURCE_PATTERNS = [
    ['main crate domain path', /\bcrate::domain::/],
    ['repository path', /\bcrate::repositories::/],
    ['async-trait', /\basync_trait\b/],
    ['axum', /\baxum::/],
    ['bashkit', /\bbashkit::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['reqwest', /\breqwest::/],
    ['rmcp', /\brmcp::/],
    ['rquickjs', /\brquickjs::/],
    ['rusqlite', /\brusqlite::/],
    ['tauri', /\btauri::/],
    ['tokio', /\btokio::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['filesystem IO', /\bstd::fs::/],
    ['network IO', /\bstd::net::/],
];

const CONTRACTS_FORBIDDEN_PACKAGES = new Set([
    'async-trait',
    'axum',
    'bashkit',
    'image',
    'miktik',
    'reqwest',
    'rmcp',
    'rquickjs',
    'rusqlite',
    'tar',
    'tauri',
    'tauritavern',
    'tokio',
    'triviumdb',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-triviumdb',
    'tt-ports',
    'ttsync-core',
    'zip',
]);

const CONTRACTS_FORBIDDEN_SOURCE_PATTERNS = [
    ['async-trait', /\basync_trait\b/],
    ['axum', /\baxum::/],
    ['bashkit', /\bbashkit::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['reqwest', /\breqwest::/],
    ['rmcp', /\brmcp::/],
    ['rquickjs', /\brquickjs::/],
    ['rusqlite', /\brusqlite::/],
    ['tauri', /\btauri::/],
    ['tokio', /\btokio::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['tt-ports', /\btt_ports::/],
    ['ttsync-core', /\bttsync_core::/],
    ['filesystem IO', /\bstd::fs::/],
    ['network IO', /\bstd::net::/],
];

const PORTS_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'bashkit',
    'image',
    'miktik',
    'reqwest',
    'rmcp',
    'rquickjs',
    'rusqlite',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-triviumdb',
    'ttsync-core',
    'zip',
]);

const PORTS_FORBIDDEN_SOURCE_PATTERNS = [
    ['axum', /\baxum::/],
    ['bashkit', /\bbashkit::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['reqwest', /\breqwest::/],
    ['rmcp', /\brmcp::/],
    ['rquickjs', /\brquickjs::/],
    ['rusqlite', /\brusqlite::/],
    ['tauri', /\btauri::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['filesystem IO', /\bstd::fs::/],
    ['network IO', /\bstd::net::/],
];

const APPLICATION_FORBIDDEN_PACKAGES = new Set([
    'async-compression',
    'axum',
    'bashkit',
    'image',
    'miktik',
    'qrcode',
    'reqwest',
    'rmcp',
    'rquickjs',
    'rusqlite',
    'tar',
    'tauri',
    'tauritavern',
    'tokio-tungstenite',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-external-import',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-mcp',
    'tt-adapter-prompt-template',
    'tt-adapter-provider-http',
    'tt-adapter-quickjs',
    'tt-adapter-workspace-shell',
    'tt-adapter-storage-core',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-vector',
    'tt-adapter-triviumdb',
    'yup-oauth2',
    'zip',
]);

const APPLICATION_FORBIDDEN_SOURCE_PATTERNS = [
    ['domain facade path', /\bcrate::domain::/],
    ['app host path', /\bcrate::app::/],
    ['infrastructure path', /\bcrate::infrastructure::/],
    ['presentation path', /\bcrate::presentation::/],
    ['platform path', /\bcrate::platform::/],
    ['axum', /\baxum::/],
    ['bashkit', /\bbashkit::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['reqwest', /\breqwest::/],
    ['rmcp', /\brmcp::/],
    ['rquickjs', /\brquickjs::/],
    ['rusqlite', /\brusqlite::/],
    ['tauri', /\btauri::/],
    ['tar', /\btar::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-external-import', /\btt_adapter_external_import::/],
    ['tt-adapter-http', /\btt_adapter_http::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media', /\btt_adapter_media::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-mcp', /\btt_adapter_mcp::/],
    ['tt-adapter-prompt-template', /\btt_adapter_prompt_template::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-quickjs', /\btt_adapter_quickjs::/],
    ['tt-adapter-workspace-shell', /\btt_adapter_workspace_shell::/],
    ['tt-adapter-storage-core', /\btt_adapter_storage_core::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-vector', /\btt_adapter_vector::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['main crate', /\btauritavern(_lib)?::/],
    ['provider oauth client', /\byup_oauth2::/],
    ['concrete hyper client', /\bhyper_util::/],
    ['concrete rustls client', /\brustls::/],
    ['tls root store', /\bwebpki_roots::/],
    ['tokio-tungstenite', /\btokio_tungstenite::/],
    ['sys-locale', /\bsys_locale::/],
    ['icu collator', /\bicu_collator::/],
    ['icu locale', /\bicu_locale_core::/],
    ['zip', /\bzip::/],
];

const ADAPTER_HTTP_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'image',
    'miktik',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-storage-userdata',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_FORBIDDEN_SOURCE_PATTERNS = [
    ['application path', /\bcrate::application::/],
    ['app host path', /\bcrate::app::/],
    ['infrastructure path', /\bcrate::infrastructure::/],
    ['presentation path', /\bcrate::presentation::/],
    ['tauri', /\btauri::/],
    ['tt-application', /\btt_application::/],
    ['main crate', /\btauritavern(_lib)?::/],
];

const ADAPTER_HTTP_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
];

const ADAPTER_TOKENIZATION_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'image',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-storage-userdata',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_TOKENIZATION_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['reqwest', /\breqwest::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
];

const ADAPTER_SYNC_FORBIDDEN_PACKAGES = new Set([
    'image',
    'miktik',
    'qrcode',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-storage-userdata',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-application',
    'zip',
]);

const ADAPTER_SYNC_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['image', /\bimage::/],
    ['qrcode', /\bqrcode::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-http', /\btt_adapter_http::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['zip', /\bzip::/],
];

const ADAPTER_ARCHIVE_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'image',
    'miktik',
    'qrcode',
    'reqwest',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-storage-userdata',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-adapter-sync',
    'tt-application',
    'ttsync-core',
]);

const ADAPTER_ARCHIVE_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['reqwest', /\breqwest::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-http', /\btt_adapter_http::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['ttsync-core', /\bttsync_core::/],
];

const ADAPTER_UPSTREAM_HTTP_BASE_FORBIDDEN_PACKAGES = [
    'axum',
    'image',
    'miktik',
    'qrcode',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-llm-observability',
    'tt-adapter-provider-http',
    'tt-adapter-sync',
    'tt-adapter-storage-userdata',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
    'zip',
];

const ADAPTER_UPSTREAM_HTTP_BASE_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
];

const ADAPTER_LLM_HTTP_FORBIDDEN_PACKAGES = new Set([
    ...ADAPTER_UPSTREAM_HTTP_BASE_FORBIDDEN_PACKAGES,
    'tt-adapter-media-http',
]);

const ADAPTER_LLM_HTTP_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_UPSTREAM_HTTP_BASE_FORBIDDEN_SOURCE_PATTERNS,
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
];

const ADAPTER_MEDIA_HTTP_FORBIDDEN_PACKAGES = new Set([
    ...ADAPTER_UPSTREAM_HTTP_BASE_FORBIDDEN_PACKAGES,
    'jsonwebtoken',
    'tokio-tungstenite',
    'tt-adapter-llm-http',
]);

const ADAPTER_MEDIA_HTTP_FORBIDDEN_DIRECT_PACKAGES = new Set([
    'tt-contracts',
]);

const ADAPTER_MEDIA_HTTP_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_UPSTREAM_HTTP_BASE_FORBIDDEN_SOURCE_PATTERNS,
    ['jsonwebtoken', /\bjsonwebtoken::/],
    ['tokio-tungstenite', /\btokio_tungstenite::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-contracts direct manifest dep', /^\s*tt-contracts\s*=/],
    ['tt-contracts', /\btt_contracts::/],
];

const ADAPTER_EXTERNAL_IMPORT_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'image',
    'miktik',
    'qrcode',
    'rmcp',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-mcp',
    'tt-adapter-provider-http',
    'tt-adapter-storage-core',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-adapter-vector',
    'tt-adapter-workspace-shell',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_EXTERNAL_IMPORT_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['rmcp', /\brmcp::/],
    ['tar', /\btar::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media', /\btt_adapter_media::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-mcp', /\btt_adapter_mcp::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-core', /\btt_adapter_storage_core::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['tt-adapter-vector', /\btt_adapter_vector::/],
    ['tt-adapter-workspace-shell', /\btt_adapter_workspace_shell::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
];

const ADAPTER_VECTOR_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'miktik',
    'qrcode',
    'rmcp',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-mcp',
    'tt-adapter-provider-http',
    'tt-adapter-storage-core',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
]);

const ADAPTER_VECTOR_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['reqwest', /\breqwest::/],
    ['rmcp', /\brmcp::/],
    ['tar', /\btar::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media', /\btt_adapter_media::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-mcp', /\btt_adapter_mcp::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-core', /\btt_adapter_storage_core::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
];

const ADAPTER_MCP_FORBIDDEN_PACKAGES = new Set([
    'async-compression',
    'axum',
    'image',
    'miktik',
    'qrcode',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-storage-core',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_MCP_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['tar', /\btar::/],
    ['tauri', /\btauri::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-core', /\btt_adapter_storage_core::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
];

const ADAPTER_STORAGE_CORE_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'image',
    'mime_guess',
    'miktik',
    'qrcode',
    'reqwest',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_STORAGE_CORE_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['mime_guess', /\bmime_guess::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['reqwest', /\breqwest::/],
    ['tar', /\btar::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-http', /\btt_adapter_http::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
    ['network IO', /\bstd::net::/],
];

const ADAPTER_STORAGE_USERDATA_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'miktik',
    'qrcode',
    'reqwest',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
]);

const ADAPTER_STORAGE_USERDATA_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['reqwest', /\breqwest::/],
    ['tar', /\btar::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-http', /\btt_adapter_http::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media', /\btt_adapter_media::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['network IO', /\bstd::net::/],
];

const ADAPTER_MEDIA_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'miktik',
    'qrcode',
    'reqwest',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-sync',
    'tt-adapter-storage-userdata',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_MEDIA_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['reqwest', /\breqwest::/],
    ['tar', /\btar::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-http', /\btt_adapter_http::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
    ['network IO', /\bstd::net::/],
];

const ADAPTER_WORKSPACE_SHELL_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'miktik',
    'qrcode',
    'reqwest',
    'rmcp',
    'rusqlite',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-mcp',
    'tt-adapter-provider-http',
    'tt-adapter-storage-core',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-vector',
    'tt-adapter-triviumdb',
    'tt-application',
    'ttsync-core',
]);

const ADAPTER_WORKSPACE_SHELL_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['reqwest', /\breqwest::/],
    ['rmcp', /\brmcp::/],
    ['tar', /\btar::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-http', /\btt_adapter_http::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media', /\btt_adapter_media::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-mcp', /\btt_adapter_mcp::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-core', /\btt_adapter_storage_core::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-vector', /\btt_adapter_vector::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
];

const ADAPTER_EXTENSION_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'image',
    'miktik',
    'qrcode',
    'tar',
    'tauri',
    'tauritavern',
    'tt-adapter-archive',
    'tt-adapter-media',
    'triviumdb',
    'tt-adapter-triviumdb',
    'tt-adapter-llm-observability',
    'tt-adapter-llm-http',
    'tt-adapter-media-http',
    'tt-adapter-provider-http',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-application',
    'ttsync-core',
]);

const ADAPTER_EXTENSION_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['image', /\bimage::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['tar', /\btar::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-media', /\btt_adapter_media::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['ttsync-core', /\bttsync_core::/],
];

const ADAPTER_QUICKJS_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'bashkit',
    'image',
    'miktik',
    'qrcode',
    'reqwest',
    'rmcp',
    'rusqlite',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-mcp',
    'tt-adapter-prompt-template',
    'tt-adapter-provider-http',
    'tt-adapter-storage-core',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-adapter-vector',
    'tt-adapter-workspace-shell',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_QUICKJS_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['bashkit', /\bbashkit::/],
    ['image', /\bimage::/],
    ['reqwest', /\breqwest::/],
    ['rusqlite', /\brusqlite::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['tt-adapter-workspace-shell', /\btt_adapter_workspace_shell::/],
    ['tt-adapter-prompt-template', /\btt_adapter_prompt_template::/],
    ['filesystem IO', /\bstd::fs::/],
    ['network IO', /\bstd::net::/],
];

const ADAPTER_PROMPT_TEMPLATE_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'bashkit',
    'image',
    'miktik',
    'qrcode',
    'reqwest',
    'rmcp',
    'rusqlite',
    'tar',
    'tauri',
    'tauritavern',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-llm-observability',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-mcp',
    'tt-adapter-provider-http',
    'tt-adapter-storage-core',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-adapter-vector',
    'tt-adapter-workspace-shell',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_PROMPT_TEMPLATE_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['bashkit', /\bbashkit::/],
    ['image', /\bimage::/],
    ['reqwest', /\breqwest::/],
    ['rusqlite', /\brusqlite::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-llm-observability', /\btt_adapter_llm_observability::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['tt-adapter-workspace-shell', /\btt_adapter_workspace_shell::/],
    ['filesystem IO', /\bstd::fs::/],
    ['network IO', /\bstd::net::/],
];

const ADAPTER_LLM_OBSERVABILITY_FORBIDDEN_PACKAGES = new Set([
    'axum',
    'bashkit',
    'image',
    'jsonwebtoken',
    'miktik',
    'qrcode',
    'reqwest',
    'rmcp',
    'rquickjs',
    'rusqlite',
    'tar',
    'tauri',
    'tauritavern',
    'tokio-tungstenite',
    'triviumdb',
    'tt-adapter-archive',
    'tt-adapter-external-import',
    'tt-adapter-http',
    'tt-adapter-llm-http',
    'tt-adapter-mcp',
    'tt-adapter-media',
    'tt-adapter-media-http',
    'tt-adapter-prompt-template',
    'tt-adapter-provider-http',
    'tt-adapter-quickjs',
    'tt-adapter-storage-core',
    'tt-adapter-storage-userdata',
    'tt-adapter-sync',
    'tt-adapter-tokenization',
    'tt-adapter-triviumdb',
    'tt-adapter-vector',
    'tt-adapter-workspace-shell',
    'tt-application',
    'ttsync-core',
    'zip',
]);

const ADAPTER_LLM_OBSERVABILITY_FORBIDDEN_SOURCE_PATTERNS = [
    ...ADAPTER_FORBIDDEN_SOURCE_PATTERNS,
    ['axum', /\baxum::/],
    ['bashkit', /\bbashkit::/],
    ['image', /\bimage::/],
    ['jsonwebtoken', /\bjsonwebtoken::/],
    ['miktik', /\bmiktik::/],
    ['qrcode', /\bqrcode::/],
    ['reqwest', /\breqwest::/],
    ['rmcp', /\brmcp::/],
    ['rquickjs', /\brquickjs::/],
    ['rusqlite', /\brusqlite::/],
    ['tar', /\btar::/],
    ['tokio-tungstenite', /\btokio_tungstenite::/],
    ['triviumdb', /\btriviumdb::/],
    ['tt-adapter-archive', /\btt_adapter_archive::/],
    ['tt-adapter-external-import', /\btt_adapter_external_import::/],
    ['tt-adapter-http', /\btt_adapter_http::/],
    ['tt-adapter-llm-http', /\btt_adapter_llm_http::/],
    ['tt-adapter-mcp', /\btt_adapter_mcp::/],
    ['tt-adapter-media', /\btt_adapter_media::/],
    ['tt-adapter-media-http', /\btt_adapter_media_http::/],
    ['tt-adapter-prompt-template', /\btt_adapter_prompt_template::/],
    ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
    ['tt-adapter-quickjs', /\btt_adapter_quickjs::/],
    ['tt-adapter-storage-core', /\btt_adapter_storage_core::/],
    ['tt-adapter-storage-userdata', /\btt_adapter_storage_userdata::/],
    ['tt-adapter-sync', /\btt_adapter_sync::/],
    ['tt-adapter-tokenization', /\btt_adapter_tokenization::/],
    ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
    ['tt-adapter-vector', /\btt_adapter_vector::/],
    ['tt-adapter-workspace-shell', /\btt_adapter_workspace_shell::/],
    ['ttsync-core', /\bttsync_core::/],
    ['zip', /\bzip::/],
    ['network IO', /\bstd::net::/],
];

export const CRATES = [
    crateConfig('tt-domain', DOMAIN_FORBIDDEN_PACKAGES, DOMAIN_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-contracts', CONTRACTS_FORBIDDEN_PACKAGES, CONTRACTS_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-ports', PORTS_FORBIDDEN_PACKAGES, PORTS_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-application', APPLICATION_FORBIDDEN_PACKAGES, APPLICATION_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-http', ADAPTER_HTTP_FORBIDDEN_PACKAGES, ADAPTER_HTTP_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-external-import', ADAPTER_EXTERNAL_IMPORT_FORBIDDEN_PACKAGES, ADAPTER_EXTERNAL_IMPORT_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-mcp', ADAPTER_MCP_FORBIDDEN_PACKAGES, ADAPTER_MCP_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-tokenization', ADAPTER_TOKENIZATION_FORBIDDEN_PACKAGES, ADAPTER_TOKENIZATION_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-sync', ADAPTER_SYNC_FORBIDDEN_PACKAGES, ADAPTER_SYNC_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-archive', ADAPTER_ARCHIVE_FORBIDDEN_PACKAGES, ADAPTER_ARCHIVE_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-llm-http', ADAPTER_LLM_HTTP_FORBIDDEN_PACKAGES, ADAPTER_LLM_HTTP_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-llm-observability', ADAPTER_LLM_OBSERVABILITY_FORBIDDEN_PACKAGES, ADAPTER_LLM_OBSERVABILITY_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig(
        'tt-adapter-media-http',
        ADAPTER_MEDIA_HTTP_FORBIDDEN_PACKAGES,
        ADAPTER_MEDIA_HTTP_FORBIDDEN_SOURCE_PATTERNS,
        { forbiddenDirectPackages: ADAPTER_MEDIA_HTTP_FORBIDDEN_DIRECT_PACKAGES },
    ),
    crateConfig('tt-adapter-vector', ADAPTER_VECTOR_FORBIDDEN_PACKAGES, ADAPTER_VECTOR_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-extension', ADAPTER_EXTENSION_FORBIDDEN_PACKAGES, ADAPTER_EXTENSION_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-storage-core', ADAPTER_STORAGE_CORE_FORBIDDEN_PACKAGES, ADAPTER_STORAGE_CORE_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-storage-userdata', ADAPTER_STORAGE_USERDATA_FORBIDDEN_PACKAGES, ADAPTER_STORAGE_USERDATA_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-media', ADAPTER_MEDIA_FORBIDDEN_PACKAGES, ADAPTER_MEDIA_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-quickjs', ADAPTER_QUICKJS_FORBIDDEN_PACKAGES, ADAPTER_QUICKJS_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-prompt-template', ADAPTER_PROMPT_TEMPLATE_FORBIDDEN_PACKAGES, ADAPTER_PROMPT_TEMPLATE_FORBIDDEN_SOURCE_PATTERNS),
    crateConfig('tt-adapter-workspace-shell', ADAPTER_WORKSPACE_SHELL_FORBIDDEN_PACKAGES, ADAPTER_WORKSPACE_SHELL_FORBIDDEN_SOURCE_PATTERNS),
];

export const MAIN_CRATE_SOURCE_RULES = [
    sourceRule('main crate removed layer shims', HOST_SRC_ROOT, [
        ['domain module declaration', /^\s*(pub\s+)?mod\s+domain\s*;/],
        ['domain shim path', /\bcrate::domain::/],
        ['application module declaration', /^\s*(pub\s+)?mod\s+application\s*;/],
        ['application shim path', /\bcrate::application::/],
    ]),
    sourceRule('main crate retired crates', HOST_SRC_ROOT, [
        ['tt-adapter-provider-http', /\btt_adapter_provider_http::/],
        ['tt-adapter-triviumdb', /\btt_adapter_triviumdb::/],
        ['triviumdb', /\btriviumdb::/],
    ]),
    sourceRule('infrastructure', path.join(HOST_SRC_ROOT, 'infrastructure'), [
        ['tt-application crate', /\btt_application::/],
    ]),
    sourceRule('platform', path.join(HOST_SRC_ROOT, 'platform'), [
        ['tt-application crate', /\btt_application::/],
    ]),
    sourceRule('app composition', path.join(HOST_SRC_ROOT, 'app', 'composition'), [
        ['repository facade', /\bcrate::domain::repositories::/],
        ['sync contract facade', /\bcrate::domain::models::sync(_automation)?::/],
    ]),
    sourceRule('presentation commands production boundary', path.join(HOST_SRC_ROOT, 'presentation', 'commands'), [
        ['direct rusqlite usage', /\brusqlite::/],
        ['adapter crate usage', /\btt_adapter_[a-z0-9_]+\b/],
        ['process-global OnceLock', /\bOnceLock\b/],
        ['process-global LazyLock', /\bLazyLock\b/],
        ['direct HostVariableScopeCoordinator usage', /\bHostVariableScopeCoordinator\b/],
        ['direct host_scope_coordinator access', /\bhost_scope_coordinator\b/],
        ['direct host scope lock', /\b(?:lock_host_variable_scopes?|lock_scopes?)\b/],
        ['direct host scope revision access', /\b(?:advance_host_scope_revision|advance_scope_revision|current_scope_revision|current_variable_revision|next_variable_revision)\b/],
        ['direct host scope lock key', /\b(?:chat|global|character|preset|script|extension)_scope_lock_key\b/],
        ['direct chat locator lock key', /\bchat_locator_lock_key\b/],
    ], { ignoreCfgTest: true }),
    sourceRule('application provider auth boundary', path.join(REPO_ROOT, 'src-tauri', 'crates', 'tt-application', 'src'), [
        ['provider oauth client', /\byup_oauth2::/],
        ['concrete hyper client', /\bhyper_util::/],
        ['concrete rustls client', /\brustls::/],
        ['tls root store', /\bwebpki_roots::/],
    ]),
    sourceRule('tt-application no process globals', path.join(REPO_ROOT, 'src-tauri', 'crates', 'tt-application', 'src'), [
        ['process-global OnceLock', /\bOnceLock\b/],
        ['process-global LazyLock', /\bLazyLock\b/],
    ], { ignoreCfgTest: true }),
];

function crateConfig(name, forbiddenPackages, forbiddenSourcePatterns, options = {}) {
    const root = path.join(RUST_CRATES_ROOT, name);
    return {
        name,
        root,
        src: path.join(root, 'src'),
        manifest: path.join(root, 'Cargo.toml'),
        forbiddenPackages: name === 'tt-adapter-extension' ? forbiddenPackages : new Set([...forbiddenPackages, 'tt-adapter-extension']),
        forbiddenDirectPackages: options.forbiddenDirectPackages ?? new Set(),
        forbiddenSourcePatterns: name === 'tt-adapter-extension' ? forbiddenSourcePatterns : [
            ...forbiddenSourcePatterns,
            ['tt-adapter-extension', /\btt_adapter_extension::/],
        ],
    };
}

function sourceRule(name, root, forbiddenSourcePatterns, options = {}) {
    return {
        name,
        root,
        forbiddenSourcePatterns,
        ignoreCfgTest: Boolean(options.ignoreCfgTest),
    };
}

function isIdentStart(ch) {
    return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || ch === '_';
}

function isIdentContinue(ch) {
    return isIdentStart(ch) || (ch >= '0' && ch <= '9');
}

function isWhitespace(ch) {
    return ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r' || ch === '\f' || ch === '\v';
}

function isHexDigit(ch) {
    return (ch >= '0' && ch <= '9') || (ch >= 'a' && ch <= 'f') || (ch >= 'A' && ch <= 'F');
}

function scanLineComment(src, pos) {
    let i = pos + 2;
    while (i < src.length && src[i] !== '\n') {
        i += 1;
    }
    return i;
}

function scanBlockComment(src, pos) {
    let depth = 1;
    let i = pos + 2;
    while (i < src.length && depth > 0) {
        if (src[i] === '/' && src[i + 1] === '*') {
            depth += 1;
            i += 2;
        } else if (src[i] === '*' && src[i + 1] === '/') {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    return i;
}

function scanStringLiteral(src, pos) {
    let i = pos + 1;
    while (i < src.length) {
        if (src[i] === '\\') {
            i += 2;
            continue;
        }
        if (src[i] === '"') {
            return i + 1;
        }
        i += 1;
    }
    return src.length;
}

function tryScanRawStringLiteral(src, pos) {
    let i;
    if (src[pos] === 'r') {
        i = pos + 1;
    } else if ((src[pos] === 'b' || src[pos] === 'c') && src[pos + 1] === 'r') {
        i = pos + 2;
    } else {
        return -1;
    }

    let hashes = 0;
    while (src[i] === '#') {
        hashes += 1;
        i += 1;
    }
    if (src[i] !== '"') {
        return -1;
    }

    i += 1;
    while (i < src.length) {
        if (src[i] === '"') {
            let matched = 0;
            while (matched < hashes && src[i + 1 + matched] === '#') {
                matched += 1;
            }
            if (matched === hashes) {
                return i + 1 + hashes;
            }
        }
        i += 1;
    }
    return src.length;
}

function tryScanCharLiteral(src, pos) {
    if (pos + 1 >= src.length) {
        return -1;
    }
    const next = src[pos + 1];
    if (next === '\\') {
        let i = pos + 2;
        if (i >= src.length || src[i] === '\n') {
            return -1;
        }
        if (src[i] === 'x') {
            i += 1;
            let digits = 0;
            while (digits < 2 && i < src.length && isHexDigit(src[i])) {
                i += 1;
                digits += 1;
            }
            return src[i] === "'" ? i + 1 : -1;
        }
        if (src[i] === 'u' && src[i + 1] === '{') {
            i += 2;
            while (i < src.length && src[i] !== '}' && src[i] !== '\n') {
                i += 1;
            }
            if (src[i] === '}' && src[i + 1] === "'") {
                return i + 2;
            }
            return -1;
        }
        return src[i + 1] === "'" ? i + 2 : -1;
    }
    if (next === "'" || next === '\n') {
        return -1;
    }
    const cp = src.codePointAt(pos + 1);
    const charLen = cp > 0xffff ? 2 : 1;
    return src[pos + 1 + charLen] === "'" ? pos + 2 + charLen : -1;
}

function advanceNonPunctToken(src, pos) {
    const ch = src[pos];
    if (isWhitespace(ch)) {
        return pos + 1;
    }
    if (ch === '/' && src[pos + 1] === '/') {
        return scanLineComment(src, pos);
    }
    if (ch === '/' && src[pos + 1] === '*') {
        return scanBlockComment(src, pos);
    }
    if (ch === '"') {
        return scanStringLiteral(src, pos);
    }
    if (ch === "'") {
        const charEnd = tryScanCharLiteral(src, pos);
        if (charEnd !== -1) {
            return charEnd;
        }
        if (isIdentStart(src[pos + 1])) {
            let i = pos + 2;
            while (i < src.length && isIdentContinue(src[i])) {
                i += 1;
            }
            return i;
        }
        return pos + 1;
    }
    if (ch === 'r' || ch === 'b' || ch === 'c') {
        const rawEnd = tryScanRawStringLiteral(src, pos);
        if (rawEnd !== -1) {
            return rawEnd;
        }
        if ((ch === 'b' || ch === 'c') && src[pos + 1] === '"') {
            return scanStringLiteral(src, pos + 1);
        }
        if (ch === 'r' && src[pos + 1] === '#' && isIdentStart(src[pos + 2])) {
            let i = pos + 3;
            while (i < src.length && isIdentContinue(src[i])) {
                i += 1;
            }
            return i;
        }
    }
    if (isIdentStart(ch)) {
        let i = pos + 1;
        while (i < src.length && isIdentContinue(src[i])) {
            i += 1;
        }
        return i;
    }
    return -1;
}

function skipTrivia(src, pos) {
    let i = pos;
    while (i < src.length) {
        if (isWhitespace(src[i])) {
            i += 1;
        } else if (src[i] === '/' && src[i + 1] === '/') {
            i = scanLineComment(src, i);
        } else if (src[i] === '/' && src[i + 1] === '*') {
            i = scanBlockComment(src, i);
        } else {
            break;
        }
    }
    return i;
}

function scanOuterAttribute(src, pos) {
    if (src[pos] !== '#' || src[pos + 1] !== '[') {
        return null;
    }
    let bracketDepth = 1;
    let i = pos + 2;
    while (i < src.length && bracketDepth > 0) {
        const next = advanceNonPunctToken(src, i);
        if (next !== -1) {
            i = next;
            continue;
        }
        if (src[i] === '[') {
            bracketDepth += 1;
        } else if (src[i] === ']') {
            bracketDepth -= 1;
        }
        i += 1;
    }
    if (bracketDepth !== 0) {
        return null;
    }
    return { end: i, inner: src.slice(pos + 2, i - 1) };
}

function tokenizeAttributeInner(inner) {
    const tokens = [];
    let i = 0;
    while (i < inner.length) {
        i = skipTrivia(inner, i);
        if (i >= inner.length) {
            break;
        }
        const ch = inner[i];
        if (ch === '"' || ch === "'") {
            const next = advanceNonPunctToken(inner, i);
            tokens.push(inner.slice(i, next));
            i = next;
            continue;
        }
        if (ch === 'r' || ch === 'b' || ch === 'c' || isIdentStart(ch)) {
            const next = advanceNonPunctToken(inner, i);
            tokens.push(inner.slice(i, next));
            i = next;
            continue;
        }
        tokens.push(ch);
        i += 1;
    }
    return tokens;
}

function isCfgTestPredicateTokens(tokens) {
    const trimmed = tokens.length > 0 && tokens[tokens.length - 1] === ','
        ? tokens.slice(0, -1)
        : tokens;
    if (trimmed.length === 1 && trimmed[0] === 'test') {
        return true;
    }
    if (
        trimmed.length >= 4
        && trimmed[0] === 'all'
        && trimmed[1] === '('
        && trimmed[trimmed.length - 1] === ')'
    ) {
        let depth = 0;
        let part = [];
        for (let idx = 2; idx < trimmed.length - 1; idx += 1) {
            const tok = trimmed[idx];
            if (tok === '(') {
                depth += 1;
                part.push(tok);
            } else if (tok === ')') {
                depth -= 1;
                part.push(tok);
            } else if (tok === ',' && depth === 0) {
                if (part.length === 1 && part[0] === 'test') {
                    return true;
                }
                part = [];
            } else {
                part.push(tok);
            }
        }
        if (depth === 0 && part.length === 1 && part[0] === 'test') {
            return true;
        }
    }
    return false;
}

function isCfgTestAttributeInner(inner) {
    const tokens = tokenizeAttributeInner(inner);
    if (tokens.length < 4 || tokens[0] !== 'cfg' || tokens[1] !== '(' || tokens[tokens.length - 1] !== ')') {
        return false;
    }
    // Verify the opening '(' matches the very last ')'.
    let depth = 0;
    for (let idx = 1; idx < tokens.length; idx += 1) {
        if (tokens[idx] === '(') {
            depth += 1;
        } else if (tokens[idx] === ')') {
            depth -= 1;
            if (depth === 0 && idx !== tokens.length - 1) {
                return false;
            }
        }
    }
    return depth === 0 && isCfgTestPredicateTokens(tokens.slice(2, -1));
}

function readKeywordAt(src, pos) {
    if (pos >= src.length || !isIdentStart(src[pos])) {
        return null;
    }
    if (src[pos] === 'r' && src[pos + 1] === '#') {
        return null;
    }
    let end = pos + 1;
    while (end < src.length && isIdentContinue(src[end])) {
        end += 1;
    }
    return { word: src.slice(pos, end), end };
}

function skipBalancedParens(src, pos) {
    if (src[pos] !== '(') {
        return pos;
    }
    let depth = 1;
    let i = pos + 1;
    while (i < src.length && depth > 0) {
        const next = advanceNonPunctToken(src, i);
        if (next !== -1) {
            i = next;
            continue;
        }
        if (src[i] === '(') {
            depth += 1;
        } else if (src[i] === ')') {
            depth -= 1;
        }
        i += 1;
    }
    return i;
}

function classifyAnnotatedItem(src, startPos) {
    let i = skipTrivia(src, startPos);
    while (i < src.length) {
        const kw = readKeywordAt(src, i);
        if (!kw) {
            return 'general';
        }
        if (kw.word === 'pub') {
            i = skipTrivia(src, kw.end);
            if (src[i] === '(') {
                i = skipTrivia(src, skipBalancedParens(src, i));
            }
            continue;
        }
        if (kw.word === 'default' || kw.word === 'async' || kw.word === 'unsafe' || kw.word === 'auto') {
            i = skipTrivia(src, kw.end);
            continue;
        }
        if (kw.word === 'const') {
            const afterConst = skipTrivia(src, kw.end);
            if (src[afterConst] === '{') {
                return 'general';
            }
            const nextKw = readKeywordAt(src, afterConst);
            if (nextKw && (nextKw.word === 'fn' || nextKw.word === 'unsafe' || nextKw.word === 'extern')) {
                i = afterConst;
                continue;
            }
            return 'semicolon';
        }
        if (kw.word === 'use' || kw.word === 'type' || kw.word === 'static' || kw.word === 'let') {
            return 'semicolon';
        }
        if (kw.word === 'extern') {
            let afterExtern = skipTrivia(src, kw.end);
            if (src[afterExtern] === '"' || (src[afterExtern] === 'r' && (src[afterExtern + 1] === '"' || src[afterExtern + 1] === '#'))) {
                const afterAbi = advanceNonPunctToken(src, afterExtern);
                if (afterAbi !== -1) {
                    afterExtern = skipTrivia(src, afterAbi);
                }
            }
            const nextKw = readKeywordAt(src, afterExtern);
            if (nextKw && nextKw.word === 'fn') {
                i = afterExtern;
                continue;
            }
            if (nextKw && nextKw.word === 'crate') {
                return 'semicolon';
            }
            return 'block-or-semicolon';
        }
        if (kw.word === 'fn') {
            const afterFn = skipTrivia(src, kw.end);
            // Function pointer types (`fn(...)`, `unsafe fn(...)`, `extern "C" fn(...)`) are
            // followed by `(`, not a function name identifier.
            if (afterFn < src.length && isIdentStart(src[afterFn])) {
                return 'block-or-semicolon';
            }
            return 'general';
        }
        if (
            kw.word === 'mod'
            || kw.word === 'struct'
            || kw.word === 'enum'
            || kw.word === 'union'
            || kw.word === 'trait'
            || kw.word === 'impl'
        ) {
            return 'block-or-semicolon';
        }
        return 'general';
    }
    return 'general';
}

const NON_GENERIC_PREFIX_KEYWORDS = new Set([
    'if',
    'while',
    'match',
    'return',
    'break',
    'continue',
    'let',
    'else',
    'in',
    'where',
    'true',
    'false',
]);

function canPrecedeGenericArgs(src, ltPos) {
    let i = ltPos - 1;
    while (i >= 0 && /\s/.test(src[i])) {
        i -= 1;
    }
    if (i < 0) {
        return false;
    }
    // Turbofish `:: <...>`
    if (src[i] === ':' && i > 0 && src[i - 1] === ':') {
        return true;
    }
    if (!isIdentContinue(src[i])) {
        return false;
    }
    let start = i;
    while (start > 0 && isIdentContinue(src[start - 1])) {
        start -= 1;
    }
    // Reject numeric literals such as `1<2` or `0x1<2`.
    if (!isIdentStart(src[start])) {
        return false;
    }
    const word = src.slice(start, i + 1);
    return !NON_GENERIC_PREFIX_KEYWORDS.has(word);
}

function isTurbofishBefore(src, ltPos) {
    let i = ltPos - 1;
    while (i >= 0 && /\s/.test(src[i])) {
        i -= 1;
    }
    return i >= 1 && src[i] === ':' && src[i - 1] === ':';
}

const FORBIDDEN_GENERIC_TOP_LEVEL_KEYWORDS = new Set([
    'as',
    'if',
    'else',
    'match',
    'loop',
    'while',
    'return',
    'break',
    'continue',
    'let',
    'move',
    'await',
]);

/**
 * Attempts to find the index right after the matching `>` for a candidate generic `<`
 * at `ltPos`. Returns `-1` if `<` is a comparison operator rather than a balanced
 * generic argument list (so comparison expressions never swallow sibling items).
 */
function findMatchingGenericClose(src, ltPos) {
    if (!canPrecedeGenericArgs(src, ltPos)) {
        return -1;
    }
    let angleDepth = 1;
    let parenDepth = 0;
    let bracketDepth = 0;
    let braceDepth = 0;
    let i = ltPos + 1;

    while (i < src.length) {
        const next = advanceNonPunctToken(src, i);
        if (next !== -1) {
            i = next;
            continue;
        }
        const ch = src[i];
        const nextCh = src[i + 1];
        if (ch === '-' && nextCh === '>') {
            i += 2;
            continue;
        }
        if (ch === '=' && nextCh === '>') {
            if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
                return -1;
            }
            i += 2;
            continue;
        }
        if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
            // Member access (`.`), error propagation (`?`), logical/equality/shift operators,
            // semicolons, and expression-only keywords (`as`, `if`, `let`, ...) cannot appear
            // directly at top level of a Rust generic argument list.
            if (ch === '.' || ch === '?' || ch === ';') {
                return -1;
            }
            if ((ch === '&' && nextCh === '&') || (ch === '|' && nextCh === '|') || (ch === '=' && nextCh === '=') || (ch === '!' && nextCh === '=')) {
                return -1;
            }
            if ((ch === '<' && (nextCh === '=' || nextCh === '<')) || (ch === '>' && nextCh === '=')) {
                return -1;
            }
            if (isIdentStart(ch)) {
                const kw = readKeywordAt(src, i);
                if (kw && FORBIDDEN_GENERIC_TOP_LEVEL_KEYWORDS.has(kw.word)) {
                    return -1;
                }
                if (kw) {
                    i = kw.end;
                    continue;
                }
            }
            if (ch === '<') {
                if (!canPrecedeGenericArgs(src, i)) {
                    return -1;
                }
                angleDepth += 1;
                i += 1;
                continue;
            }
            if (ch === '>') {
                angleDepth -= 1;
                i += 1;
                if (angleDepth === 0) {
                    return i;
                }
                continue;
            }
        }
        if (ch === '(') {
            parenDepth += 1;
            i += 1;
        } else if (ch === ')') {
            if (parenDepth === 0) {
                return -1;
            }
            parenDepth -= 1;
            i += 1;
        } else if (ch === '[') {
            bracketDepth += 1;
            i += 1;
        } else if (ch === ']') {
            if (bracketDepth === 0) {
                return -1;
            }
            bracketDepth -= 1;
            i += 1;
        } else if (ch === '{') {
            braceDepth += 1;
            i += 1;
        } else if (ch === '}') {
            if (braceDepth === 0) {
                return -1;
            }
            braceDepth -= 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    return -1;
}

function scanCfgTestAnnotatedItemEnd(src, afterAttrPos, enclosingContext = 'top') {
    let i = skipTrivia(src, afterAttrPos);
    while (i < src.length && src[i] === '#' && src[i + 1] === '[') {
        const attr = scanOuterAttribute(src, i);
        if (!attr) {
            return src.length;
        }
        i = skipTrivia(src, attr.end);
    }

    const kind = classifyAnnotatedItem(src, i);
    const insideListDelimiter = enclosingContext === 'tuple-type'
        || enclosingContext === 'expr-paren'
        || enclosingContext === 'expr-bracket';
    // In Rust grammar, bare `Ident<...>` is only a generic argument list in type/item-signature
    // positions; expression contexts require turbofish `::<...>` so bare `a < b, c > d` is always
    // comparison and never spans across an argument-separating comma.
    let inTypeContext = enclosingContext === 'tuple-type' || kind === 'block-or-semicolon';
    let parenDepth = 0;
    let bracketDepth = 0;
    let braceDepth = 0;

    while (i < src.length) {
        const next = advanceNonPunctToken(src, i);
        if (next !== -1) {
            i = next;
            continue;
        }

        const ch = src[i];
        const nextCh = src[i + 1];
        if (ch === '-' && nextCh === '>') {
            if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
                inTypeContext = true;
            }
            i += 2;
            continue;
        }
        if (ch === '=' && nextCh === '>') {
            if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
                inTypeContext = false;
            }
            i += 2;
            continue;
        }
        if (ch === ':' && nextCh === ':') {
            i += 2;
            continue;
        }
        if (ch === ':' && parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
            inTypeContext = true;
            i += 1;
            continue;
        }
        if (ch === '=' && nextCh !== '=' && parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
            inTypeContext = false;
            i += 1;
            continue;
        }
        if (ch === '<' && parenDepth === 0 && bracketDepth === 0 && braceDepth === 0 && nextCh !== '=' && nextCh !== '<') {
            if (inTypeContext || isTurbofishBefore(src, i)) {
                const genericEnd = findMatchingGenericClose(src, i);
                if (genericEnd !== -1) {
                    i = genericEnd;
                    continue;
                }
            }
            i += 1;
        } else if (ch === '(') {
            parenDepth += 1;
            i += 1;
        } else if (ch === ')') {
            if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
                return i;
            }
            parenDepth -= 1;
            i += 1;
        } else if (ch === '[') {
            bracketDepth += 1;
            i += 1;
        } else if (ch === ']') {
            if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
                return i;
            }
            bracketDepth -= 1;
            i += 1;
        } else if (ch === '{') {
            braceDepth += 1;
            i += 1;
        } else if (ch === '}') {
            if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
                return i;
            }
            braceDepth -= 1;
            i += 1;
            if (braceDepth === 0 && parenDepth === 0 && bracketDepth === 0) {
                if (kind === 'block-or-semicolon') {
                    return i;
                }
                if (kind === 'general') {
                    const lookahead = skipTrivia(src, i);
                    if (src[lookahead] === '=' && src[lookahead + 1] === '>') {
                        continue;
                    }
                    const nextKw = readKeywordAt(src, lookahead);
                    if (nextKw && nextKw.word === 'else') {
                        continue;
                    }
                    return i;
                }
            }
        } else if (ch === ';') {
            if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
                return i + 1;
            }
            i += 1;
        } else if (ch === ',') {
            if ((kind === 'general' || insideListDelimiter) && parenDepth === 0 && bracketDepth === 0 && braceDepth === 0) {
                return i + 1;
            }
            i += 1;
        } else if (isIdentStart(ch)) {
            const kw = readKeywordAt(src, i);
            if (kw) {
                if (parenDepth === 0 && bracketDepth === 0 && braceDepth === 0 && kw.word === 'as') {
                    inTypeContext = true;
                }
                i = kw.end;
                continue;
            }
            i += 1;
        } else {
            i += 1;
        }
    }

    return src.length;
}

/**
 * Strips `#[cfg(test)]` modules/items from Rust source while preserving exact 1-based line numbers.
 * Returns the production lines array with stripped lines replaced by empty strings.
 */
export function stripCfgTestProductionLines(source) {
    const normalized = String(source).replace(/\r\n/g, '\n');
    const originalLines = normalized.split('\n');
    const strippedRanges = [];
    /** @type {Array<'tuple-type' | 'expr-paren' | 'expr-bracket' | 'enum-body' | 'brace'>} */
    const delimiterStack = [];
    /** @type {'struct' | 'enum' | null} */
    let pendingTypeDecl = null;

    let i = 0;
    while (i < normalized.length) {
        const next = advanceNonPunctToken(normalized, i);
        if (next !== -1) {
            i = next;
            continue;
        }
        const ch = normalized[i];
        if (isIdentStart(ch)) {
            const kw = readKeywordAt(normalized, i);
            if (kw) {
                if (kw.word === 'struct') {
                    pendingTypeDecl = 'struct';
                } else if (kw.word === 'enum') {
                    pendingTypeDecl = 'enum';
                } else if (
                    kw.word === 'fn'
                    || kw.word === 'impl'
                    || kw.word === 'trait'
                    || kw.word === 'mod'
                    || kw.word === 'let'
                    || kw.word === 'const'
                    || kw.word === 'static'
                    || kw.word === 'type'
                ) {
                    pendingTypeDecl = null;
                }
                i = kw.end;
                continue;
            }
        }
        if (ch === ';') {
            pendingTypeDecl = null;
            i += 1;
            continue;
        }
        if (ch === '(') {
            const parent = delimiterStack[delimiterStack.length - 1];
            const kind = pendingTypeDecl === 'struct' || parent === 'enum-body'
                ? 'tuple-type'
                : 'expr-paren';
            pendingTypeDecl = null;
            delimiterStack.push(kind);
            i += 1;
            continue;
        }
        if (ch === '[') {
            delimiterStack.push('expr-bracket');
            i += 1;
            continue;
        }
        if (ch === '{') {
            const kind = pendingTypeDecl === 'enum' ? 'enum-body' : 'brace';
            pendingTypeDecl = null;
            delimiterStack.push(kind);
            i += 1;
            continue;
        }
        if (ch === ')' || ch === ']' || ch === '}') {
            pendingTypeDecl = null;
            if (delimiterStack.length > 0) {
                delimiterStack.pop();
            }
            i += 1;
            continue;
        }
        if (ch === '#' && normalized[i + 1] === '[') {
            const attr = scanOuterAttribute(normalized, i);
            if (attr && isCfgTestAttributeInner(attr.inner)) {
                const enclosing = delimiterStack[delimiterStack.length - 1] ?? 'top';
                const itemEnd = scanCfgTestAnnotatedItemEnd(normalized, attr.end, enclosing);
                strippedRanges.push([i, itemEnd]);
                i = itemEnd;
                continue;
            }
            if (attr) {
                i = attr.end;
                continue;
            }
        }
        i += 1;
    }

    if (strippedRanges.length === 0) {
        return originalLines;
    }

    const chunks = [];
    let cursor = 0;
    for (const [start, end] of strippedRanges) {
        if (start > cursor) {
            chunks.push(normalized.slice(cursor, start));
        }
        const segment = normalized.slice(start, end);
        let newlines = '';
        for (let k = 0; k < segment.length; k += 1) {
            if (segment[k] === '\n') {
                newlines += '\n';
            }
        }
        chunks.push(newlines);
        cursor = end;
    }
    if (cursor < normalized.length) {
        chunks.push(normalized.slice(cursor));
    }

    const strippedLines = chunks.join('').split('\n');
    return strippedLines.map((line, index) => (
        line !== originalLines[index] && line.trim() === '' ? '' : line
    ));
}

function toPosixPath(value) {
    return String(value).replace(/\\/g, '/');
}

function loadWorkspaceMetadata() {
    const result = spawnSync('cargo', [
        'metadata',
        '--manifest-path',
        WORKSPACE_MANIFEST,
        '--all-features',
        '--format-version',
        '1',
    ], {
        cwd: REPO_ROOT,
        encoding: 'utf8',
        maxBuffer: 64 * 1024 * 1024,
    });

    if (result.status !== 0) {
        throw new Error(`cargo metadata failed:\n${result.stderr || result.stdout}`);
    }

    return JSON.parse(result.stdout);
}

export function indexWorkspaceMetadata(metadata) {
    const packages = new Map((metadata.packages ?? []).map((entry) => [entry.id, entry]));
    const nodes = new Map((metadata.resolve?.nodes ?? []).map((entry) => [entry.id, entry]));
    const workspacePackages = new Map(
        (metadata.workspace_members ?? []).map((id) => [packages.get(id)?.name, id]),
    );
    return { packages, nodes, workspacePackages };
}

async function listFiles(dir) {
    const entries = await fs.readdir(dir, { withFileTypes: true });
    const files = [];

    for (const entry of entries) {
        const fullPath = path.join(dir, entry.name);
        if (entry.isDirectory()) {
            files.push(...await listFiles(fullPath));
            continue;
        }
        if (entry.isFile()) {
            files.push(fullPath);
        }
    }

    return files;
}

async function fileExists(filePath) {
    try {
        await fs.access(filePath);
        return true;
    } catch {
        return false;
    }
}

async function crateFiles(config) {
    const files = [
        ...(await listFiles(config.src)).filter((file) => file.endsWith('.rs')),
        config.manifest,
    ];
    const buildScript = path.join(config.root, 'build.rs');
    if (await fileExists(buildScript)) {
        files.push(buildScript);
    }
    return files;
}

async function sourceRuleFiles(config) {
    return (await listFiles(config.root)).filter((file) => file.endsWith('.rs'));
}

export function checkSourceRuleText(config, relPath, text) {
    const violations = [];
    const lines = config.ignoreCfgTest
        ? stripCfgTestProductionLines(text)
        : text.split(/\r?\n/);
    lines.forEach((line, index) => {
        for (const [kind, pattern] of config.forbiddenSourcePatterns) {
            if (pattern.test(line)) {
                violations.push(`${relPath}:${index + 1}: ${config.name} ${kind}: ${line.trim()}`);
            }
        }
    });
    return violations;
}

async function checkSourceBoundaries(config) {
    const violations = [];

    for (const filePath of await crateFiles(config)) {
        const relPath = toPosixPath(path.relative(REPO_ROOT, filePath));
        const text = await fs.readFile(filePath, 'utf8');
        violations.push(...checkSourceRuleText(config, relPath, text));
    }

    return violations;
}

async function checkMainCrateSourceRule(config) {
    const violations = [];

    for (const filePath of await sourceRuleFiles(config)) {
        const relPath = toPosixPath(path.relative(REPO_ROOT, filePath));
        const text = await fs.readFile(filePath, 'utf8');
        violations.push(...checkSourceRuleText(config, relPath, text));
    }

    return violations;
}

function checkDependencyTree(config) {
    const violations = [];

    const result = spawnSync('cargo', [
        'tree',
        '--manifest-path',
        WORKSPACE_MANIFEST,
        '-p',
        config.name,
        ...DEPENDENCY_TREE_ARGS,
        '--prefix',
        'none',
    ], {
        cwd: REPO_ROOT,
        encoding: 'utf8',
    });

    if (result.status !== 0) {
        return [`${config.name} cargo tree (${DEPENDENCY_TREE_LABEL}) failed:\n${result.stderr || result.stdout}`];
    }

    const packages = new Set(
        result.stdout
            .split(/\r?\n/)
            .map((line) => line.trim().split(/\s+/)[0])
            .filter(Boolean),
    );

    for (const name of config.forbiddenPackages) {
        if (packages.has(name)) {
            violations.push(`${config.name} ${DEPENDENCY_TREE_LABEL} dependency tree includes forbidden package: ${name}`);
        }
    }

    return violations;
}

// The all-features workspace graph is an upper bound. Skip the exact per-crate tree only when
// Cargo exposed the root completely and no forbidden package is reachable from it.
function metadataMayContainForbiddenPackage(config, metadata) {
    const rootId = metadata.workspacePackages.get(config.name);
    const rootPackage = metadata.packages.get(rootId);
    const rootNode = metadata.nodes.get(rootId);
    if (!rootPackage || !rootNode) {
        return true;
    }

    const activeFeatures = new Set(rootNode.features);
    if (Object.keys(rootPackage.features).some((feature) => !activeFeatures.has(feature))) {
        return true;
    }

    const directPackages = new Set(rootNode.deps.map((dependency) => metadata.packages.get(dependency.pkg)?.name));
    if (rootPackage.dependencies.some((dependency) => !directPackages.has(dependency.name))) {
        return true;
    }

    const seen = new Set();
    const pending = [rootId];
    while (pending.length > 0) {
        const id = pending.pop();
        if (seen.has(id)) {
            continue;
        }
        seen.add(id);

        if (config.forbiddenPackages.has(metadata.packages.get(id)?.name)) {
            return true;
        }
        pending.push(...(metadata.nodes.get(id)?.dependencies ?? []));
    }

    return false;
}

function formatDependencyQualifiers(dependency) {
    const qualifiers = [
        dependency.kind,
        dependency.optional ? 'optional' : null,
        dependency.target,
        dependency.rename ? `renamed as ${dependency.rename}` : null,
    ].filter(Boolean);
    return qualifiers.length > 0 ? ` (${qualifiers.join(', ')})` : '';
}

export function checkDirectDependencies(config, metadata) {
    const rustPackage = metadata.packages.get(metadata.workspacePackages.get(config.name));
    if (!rustPackage) {
        return [`${config.name} package missing from cargo metadata`];
    }

    const forbiddenDirectPackages = config.forbiddenDirectPackages ?? new Set();
    return (rustPackage.dependencies ?? [])
        .filter((dependency) => (
            config.forbiddenPackages.has(dependency.name)
            || forbiddenDirectPackages.has(dependency.name)
        ))
        .map((dependency) => {
            const suffix = formatDependencyQualifiers(dependency);
            return `${config.name} Cargo.toml declares forbidden dependency: ${dependency.name}${suffix}`;
        });
}

export function checkRetiredWorkspacePackages(metadata, retiredPackages = RETIRED_WORKSPACE_PACKAGES) {
    const violations = [];
    const reportedWorkspaceMemberIds = new Set();

    for (const [memberName, memberId] of metadata.workspacePackages.entries()) {
        const rustPackage = metadata.packages.get(memberId);
        const resolvedName = rustPackage?.name ?? memberName;

        if (resolvedName && retiredPackages.has(resolvedName)) {
            violations.push(`workspace still contains retired member crate: ${resolvedName}`);
            reportedWorkspaceMemberIds.add(memberId);
            if (rustPackage?.id) {
                reportedWorkspaceMemberIds.add(rustPackage.id);
            }
        }

        for (const dependency of rustPackage?.dependencies ?? []) {
            if (retiredPackages.has(dependency.name)) {
                const suffix = formatDependencyQualifiers(dependency);
                violations.push(
                    `${resolvedName} Cargo.toml declares retired package: ${dependency.name}${suffix}`,
                );
            }
        }
    }

    for (const pkg of metadata.packages.values()) {
        if (retiredPackages.has(pkg.name) && !reportedWorkspaceMemberIds.has(pkg.id)) {
            violations.push(`workspace dependency graph includes retired package: ${pkg.name} (${pkg.id})`);
        }
    }

    return violations;
}

async function main() {
    const metadata = indexWorkspaceMetadata(loadWorkspaceMetadata());
    const violations = [
        ...checkRetiredWorkspacePackages(metadata),
    ];
    for (const config of CRATES) {
        violations.push(
            ...checkDirectDependencies(config, metadata),
            ...(await checkSourceBoundaries(config)),
            ...(metadataMayContainForbiddenPackage(config, metadata) ? checkDependencyTree(config) : []),
        );
    }
    for (const config of MAIN_CRATE_SOURCE_RULES) {
        violations.push(...await checkMainCrateSourceRule(config));
    }

    if (violations.length > 0) {
        console.error(`[rust-crate-boundaries] FAILED\n${violations.join('\n')}`);
        process.exitCode = 1;
        return;
    }

    console.log(`[rust-crate-boundaries] clean (${CRATES.map((config) => config.name).join(', ')})`);
}

const isDirectMainInvocation = (() => {
    if (!process.argv[1]) {
        return false;
    }
    const currentFile = fileURLToPath(import.meta.url);
    try {
        return realpathSync(process.argv[1]) === realpathSync(currentFile);
    } catch {
        return path.resolve(process.argv[1]) === currentFile;
    }
})();

if (isDirectMainInvocation) {
    main().catch((error) => {
        console.error('[rust-crate-boundaries] failed:', error);
        process.exitCode = 1;
    });
}
