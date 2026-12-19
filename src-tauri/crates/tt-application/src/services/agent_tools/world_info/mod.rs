mod descriptors;
mod handlers;

pub(super) use descriptors::{
    worldinfo_list_catalog_descriptor, worldinfo_read_entry_descriptor, worldinfo_search_descriptor,
};
pub(super) use handlers::{list_catalog, read_entry, search};

pub(super) const WORLDINFO_LIST_CATALOG: &str = "worldinfo.list_catalog";
pub(super) const WORLDINFO_SEARCH: &str = "worldinfo.search";
pub(super) const WORLDINFO_READ_ENTRY: &str = "worldinfo.read_entry";
