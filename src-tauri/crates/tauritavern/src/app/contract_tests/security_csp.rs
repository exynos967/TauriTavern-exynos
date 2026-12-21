use std::collections::HashMap;
use std::path::Path;

use serde_json::{Value, json};

#[cfg(feature = "custom-protocol")]
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
#[cfg(feature = "custom-protocol")]
use sha2::{Digest, Sha256};
#[cfg(feature = "custom-protocol")]
use tauri::utils::assets::{AssetKey, CspHash, STYLE_NONCE_TOKEN};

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
        json!(["style-src"]),
        "only style-src may disable asset CSP modification so script-src hashes stay active while style-src 'unsafe-inline' is not neutralized"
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

    let script_src = directives
        .get("script-src")
        .expect("script-src directive must be present");
    for required in ["'self'", "'unsafe-eval'", "'wasm-unsafe-eval'"] {
        assert!(
            script_src.contains(&required),
            "script-src missing required source {required}: {script_src:?}"
        );
    }
    for forbidden in ["'unsafe-inline'", "data:", "blob:", "*"] {
        assert!(
            !script_src.contains(&forbidden),
            "script-src must NOT contain {forbidden}: {script_src:?}"
        );
    }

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

/// Normalizes line endings identically to HTML spec / `tauri_utils::html2::normalize_script_for_csp`.
#[cfg(feature = "custom-protocol")]
fn normalize_script_for_csp(input: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'\r' {
            output.push(b'\n');
            if index + 1 < input.len() && input[index + 1] == b'\n' {
                index += 2;
            } else {
                index += 1;
            }
        } else {
            output.push(input[index]);
            index += 1;
        }
    }
    output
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
fn production_context_hashes_importmap_preserves_style_inline_and_survives_host_resource_adapter() {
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
        disabled.can_modify("script-src"),
        "script-src CSP hash injection must remain enabled in compiled Tauri Context"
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

    let importmap_body = extract_importmap_script_body(&index_html);
    let importmap_json: Value = serde_json::from_str(importmap_body.trim())
        .expect("static <script type=\"importmap\"> body must be valid JSON");
    assert!(
        importmap_json["imports"]
            .as_object()
            .is_some_and(|imports| !imports.is_empty()),
        "static importmap must define a non-empty imports map"
    );

    let normalized = normalize_script_for_csp(importmap_body.as_bytes());
    let digest = Sha256::digest(&normalized);
    let expected_importmap_hash = format!("'sha256-{}'", BASE64.encode(digest));

    let mut found_importmap_script_hash = false;
    let mut style_hashes = Vec::new();
    for csp_hash in ctx.assets().csp_hashes(&index_key) {
        match csp_hash {
            CspHash::Script(hash) => {
                if hash == expected_importmap_hash {
                    found_importmap_script_hash = true;
                }
            }
            CspHash::Style(hash) => {
                style_hashes.push(hash.to_string());
            }
            _ => {}
        }
    }

    assert!(
        found_importmap_script_hash,
        "tauri::generate_context!() csp_hashes for index.html must include importmap hash {expected_importmap_hash}"
    );
    assert!(
        style_hashes.is_empty(),
        "tauri::generate_context!() csp_hashes for index.html must contain ZERO CspHash::Style entries, got: {style_hashes:?}"
    );

    let raw_hashes = collect_csp_hashes(ctx.assets(), &index_key);
    assert!(!raw_hashes.is_empty());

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
