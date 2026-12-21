use serde::{Deserialize, Serialize};

/// Extension type enum
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExtensionType {
    /// Built-in extension
    System,
}

/// A built-in extension shipped by TauriTavern.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Extension {
    /// Name of the extension (folder name)
    pub name: String,
    /// Type of the extension
    pub extension_type: ExtensionType,
}
