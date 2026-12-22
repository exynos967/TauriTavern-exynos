use std::collections::HashMap;
use std::path::Path;

use serde_json::{Value, json};

#[cfg(feature = "custom-protocol")]
use tauri::utils::assets::{AssetKey, CspHash, SCRIPT_NONCE_TOKEN, STYLE_NONCE_TOKEN};

#[cfg(feature = "custom-protocol")]
use crate::presentation::web_resources::tauri_resource_adapter::read_host_resource_paths_as_empty_assets;

fn parse_csp_directives(csp: &str) -> HashMap<&str, Vec<&str>> {
    let mut directives = HashMap::new();
    for raw_directive in csp.split(';') {
        let trimmed = raw_directive.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_ascii_whitespace();
        let name = parts
            .next()
            .expect("non-empty CSP directive must have a directive name");
        let values: Vec<&str> = parts.collect();
        let previous = directives.insert(name, values);
        assert!(
            previous.is_none(),
            "duplicate CSP directive in tauri.conf.json: {name}"
        );
    }
    directives
}

#[test]
fn tauri_conf_security_and_csp_directives_match_production_contract() {
    let conf_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json");
    let raw = std::fs::read_to_string(&conf_path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", conf_path.display()));
    let config: Value = serde_json::from_str(&raw).expect("tauri.conf.json must be valid JSON");

    assert_eq!(
        config["app"]["withGlobalTauri"].as_bool(),
        Some(false),
        "app.withGlobalTauri must be disabled"
    );

    assert_eq!(
        config["app"]["security"]["dangerousDisableAssetCspModification"],
        json!(["style-src", "script-src"]),
        "style-src and script-src must disable asset CSP modification so injected 'sha256-...' hashes never neutralize 'unsafe-inline'"
    );

    let csp = config["app"]["security"]["csp"]
        .as_str()
        .expect("app.security.csp must be a string");
    let directives = parse_csp_directives(csp);

    assert_eq!(
        directives.get("default-src").map(Vec::as_slice),
        Some(["'self'"].as_slice())
    );
    assert_eq!(
        directives.get("object-src").map(Vec::as_slice),
        Some(["'none'"].as_slice())
    );
    assert_eq!(
        directives.get("form-action").map(Vec::as_slice),
        Some(["'self'"].as_slice())
    );

    assert_eq!(
        directives.get("base-uri").map(Vec::as_slice),
        Some(["'self'"].as_slice())
    );

    let script_src = directives
        .get("script-src")
        .expect("script-src directive must be present");
    assert_eq!(
        script_src.as_slice(),
        [
            "'self'",
            "'unsafe-inline'",
            "'unsafe-eval'",
            "'wasm-unsafe-eval'",
            "blob:",
            "data:",
            "https:",
        ]
    );
    assert!(
        script_src
            .iter()
            .all(|token| !token.starts_with("'sha256-")),
        "script-src must not contain 'sha256-...' hashes that neutralize 'unsafe-inline': {script_src:?}"
    );
    for source in ["ws:", "wss:"] {
        assert!(directives["connect-src"].contains(&source));
    }
    assert!(directives["font-src"].contains(&"blob:"));

    let style_src = directives
        .get("style-src")
        .expect("style-src directive must be present");
    assert!(
        style_src.contains(&"'unsafe-inline'"),
        "style-src must include 'unsafe-inline': {style_src:?}"
    );

    let frame_src = directives
        .get("frame-src")
        .expect("frame-src directive must be present");
    for required in [
        "data:",
        "https:",
        "http:",
        "tt-sandbox:",
        "http://tt-sandbox.localhost",
        "https://tt-sandbox.localhost",
    ] {
        assert!(
            frame_src.contains(&required),
            "frame-src missing required sandbox origin {required}: {frame_src:?}"
        );
    }
}

#[test]
fn sandbox_documents_keep_their_own_network_and_script_restrictions() {
    use crate::presentation::web_resources::sandbox_protocol::SANDBOX_CSP;

    let sandbox = parse_csp_directives(SANDBOX_CSP);
    for directive in ["default-src", "object-src", "base-uri", "form-action"] {
        assert_eq!(sandbox[directive], ["'none'"]);
    }
    assert_eq!(sandbox["connect-src"], ["data:", "blob:"]);
    assert_eq!(
        sandbox["script-src"],
        [
            "'unsafe-inline'",
            "'unsafe-eval'",
            "'wasm-unsafe-eval'",
            "data:",
            "blob:",
        ]
    );
}

#[cfg(feature = "custom-protocol")]
fn extract_importmap_script_body(html: &str) -> &str {
    let lower = html.to_ascii_lowercase();
    let mut matches = Vec::new();
    let mut search_from = 0;

    while let Some(rel_start) = lower[search_from..].find("<script") {
        let tag_start = search_from + rel_start;
        let rel_tag_end = lower[tag_start..]
            .find('>')
            .expect("unclosed <script> opening tag in embedded index.html");
        let open_tag_end = tag_start + rel_tag_end;
        let open_tag = &lower[tag_start..=open_tag_end];
        let body_start = open_tag_end + 1;
        let rel_close = lower[body_start..]
            .find("</script>")
            .expect("missing </script> closing tag in embedded index.html");
        let body_end = body_start + rel_close;

        if open_tag.contains("type=\"importmap\"") || open_tag.contains("type='importmap'") {
            matches.push(&html[body_start..body_end]);
        }

        search_from = body_end + "</script>".len();
    }

    assert_eq!(
        matches.len(),
        1,
        "embedded index.html must contain exactly one <script type=\"importmap\"> tag (found {})",
        matches.len()
    );
    matches[0]
}

#[cfg(feature = "custom-protocol")]
fn collect_csp_hashes<R: tauri::Runtime>(
    assets: &dyn tauri::Assets<R>,
    key: &AssetKey,
) -> Vec<(String, String)> {
    assets
        .csp_hashes(key)
        .map(|hash| (hash.directive().to_string(), hash.hash().to_string()))
        .collect()
}

#[cfg(feature = "custom-protocol")]
#[test]
fn production_context_disables_script_and_style_csp_hashes_and_survives_host_resource_adapter() {
    let mut ctx: tauri::Context<tauri::Wry> = tauri::generate_context!();

    assert!(
        !ctx.config().app.with_global_tauri,
        "compiled Tauri Context must have with_global_tauri == false"
    );
    let disabled = &ctx
        .config()
        .app
        .security
        .dangerous_disable_asset_csp_modification;
    assert!(
        !disabled.can_modify("script-src"),
        "script-src CSP modification must be disabled so injected hashes never neutralize 'unsafe-inline'"
    );
    assert!(
        !disabled.can_modify("style-src"),
        "style-src CSP modification must be disabled so 'unsafe-inline' is never neutralized"
    );

    let index_key = AssetKey::from("index.html");
    let raw_index_bytes = ctx
        .assets()
        .get(&index_key)
        .expect("embedded custom-protocol context must contain index.html")
        .into_owned();
    let index_html =
        String::from_utf8(raw_index_bytes.clone()).expect("embedded index.html must be UTF-8");

    assert!(
        !index_html.contains(STYLE_NONCE_TOKEN),
        "embedded index.html must not contain Tauri style nonce tokens when style-src modification is disabled"
    );
    assert!(
        !index_html.contains(SCRIPT_NONCE_TOKEN),
        "embedded index.html must not contain Tauri script nonce tokens when script-src modification is disabled"
    );

    let importmap_body = extract_importmap_script_body(&index_html);
    let importmap_json: Value = serde_json::from_str(importmap_body.trim())
        .expect("static <script type=\"importmap\"> body must be valid JSON");
    assert!(
        importmap_json["imports"]
            .as_object()
            .is_some_and(|imports| !imports.is_empty()),
        "static importmap must define a non-empty imports map"
    );

    let mut script_hashes = Vec::new();
    let mut style_hashes = Vec::new();
    for csp_hash in ctx.assets().csp_hashes(&index_key) {
        match csp_hash {
            CspHash::Script(hash) => {
                script_hashes.push(hash.to_string());
            }
            CspHash::Style(hash) => {
                style_hashes.push(hash.to_string());
            }
            _ => {}
        }
    }

    assert!(
        script_hashes.is_empty(),
        "tauri::generate_context!() csp_hashes for index.html must contain ZERO CspHash::Script entries, got: {script_hashes:?}"
    );
    assert!(
        style_hashes.is_empty(),
        "tauri::generate_context!() csp_hashes for index.html must contain ZERO CspHash::Style entries, got: {style_hashes:?}"
    );

    let raw_hashes = collect_csp_hashes(ctx.assets(), &index_key);

    // Wrapping embedded assets with EmbeddedAssetsWithEmptyHostResources must preserve csp_hashes identically.
    read_host_resource_paths_as_empty_assets(&mut ctx);
    let wrapped_hashes = collect_csp_hashes(ctx.assets(), &index_key);
    assert_eq!(
        wrapped_hashes, raw_hashes,
        "EmbeddedAssetsWithEmptyHostResources must preserve index.html csp_hashes identically"
    );
    assert_eq!(
        ctx.assets()
            .get(&index_key)
            .expect("wrapped assets must still serve index.html")
            .as_ref(),
        raw_index_bytes.as_slice()
    );
    assert_eq!(
        ctx.assets()
            .get(&AssetKey::from("backgrounds/probe.png"))
            .expect("host resource path must resolve to empty asset sentinel")
            .as_ref(),
        b"".as_slice()
    );
}
