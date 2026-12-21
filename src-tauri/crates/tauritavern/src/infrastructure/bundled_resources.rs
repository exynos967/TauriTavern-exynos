use tauri::AppHandle;

use crate::infrastructure::assets::{BundledResources, read_resource_bytes};
use tt_domain::errors::DomainError;

#[derive(Clone)]
pub(crate) struct BundledResourceStore {
    app_handle: AppHandle,
}

impl BundledResourceStore {
    pub(crate) fn new(app_handle: AppHandle) -> Self {
        Self { app_handle }
    }
}

impl BundledResources for BundledResourceStore {
    fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>, DomainError> {
        read_resource_bytes(&self.app_handle, relative_path)
    }
}
