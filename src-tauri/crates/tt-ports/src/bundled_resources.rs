use serde::de::DeserializeOwned;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;

/// Read-only access to bundled application default resources.
pub trait BundledResources: Send + Sync {
    fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>, DomainError>;
    fn list_default_files_under(&self, root: &str, prefix: &str) -> Vec<String>;
}

pub fn read_resource_text(
    resources: &dyn BundledResources,
    relative_path: &str,
) -> Result<String, DomainError> {
    let bytes = resources.read_bytes(relative_path)?;
    String::from_utf8(bytes).map_err(|error| {
        DomainError::InvalidData(format!(
            "Resource '{}' is not valid UTF-8: {}",
            relative_path, error
        ))
    })
}

pub fn read_resource_json<T: DeserializeOwned>(
    resources: &dyn BundledResources,
    relative_path: &str,
) -> Result<T, DomainError> {
    let text = read_resource_text(resources, relative_path)?;
    serde_json::from_str(&text).map_err(|error| {
        DomainError::InvalidData(format!(
            "Invalid JSON resource '{}': {}",
            relative_path, error
        ))
    })
}

pub fn read_resource_document(
    resources: &dyn BundledResources,
    relative_path: &str,
) -> Result<JsonDocument, DomainError> {
    let bytes = resources.read_bytes(relative_path)?;
    JsonDocument::parse(&bytes).map_err(|error| {
        DomainError::InvalidData(format!(
            "Invalid JSON resource '{}': {}",
            relative_path, error
        ))
    })
}
