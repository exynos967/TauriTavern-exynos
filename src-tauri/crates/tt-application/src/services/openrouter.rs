use std::collections::HashMap;

use crate::services::client_attribution;

pub(crate) fn attribution_headers() -> HashMap<String, String> {
    client_attribution::headers()
        .into_iter()
        .chain([
            ("X-OpenRouter-Title", client_attribution::TITLE),
            ("X-OpenRouter-Categories", "roleplay,general-chat"),
        ])
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}
