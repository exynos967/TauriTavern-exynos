pub mod png_card_metadata;
pub mod sqlite_migration;
pub mod sqlite_sync_projection;

mod blocking;
mod hashing;
pub mod repositories;
mod zipkit;

pub use png_card_metadata::PngCharacterCardEmbedder;
pub use repositories::{
    FileContentRepository, FileSkillRepository, FileSpriteRepository,
    META_CHARACTERS_SQLITE_TRUTH_MIGRATED, SqliteAgentProfileRepository, SqliteAgentRepository,
    SqliteCharacterRepository, SqliteWorldCompilerRepository, SqliteWorldInfoRepository,
    estimate_character_structured_bytes, export_character_structured_files,
};
pub use sqlite_sync_projection::SqliteSyncProjection;

#[cfg(test)]
pub(crate) mod test_support {
    use std::io::Write;
    use tt_domain::errors::DomainError;
    use tt_ports::data_archive::StructuredExportSink;

    #[derive(Default)]
    pub(crate) struct VecStructuredExportSink {
        pub(crate) entries: Vec<(String, Vec<u8>)>,
    }

    impl StructuredExportSink for VecStructuredExportSink {
        fn ensure_not_cancelled(&self) -> Result<(), DomainError> {
            Ok(())
        }

        fn write_entry_with(
            &mut self,
            rel_path: &str,
            write_body: &mut dyn FnMut(&mut dyn Write) -> Result<(), DomainError>,
        ) -> Result<(), DomainError> {
            let mut bytes = Vec::new();
            write_body(&mut bytes)?;
            self.entries.push((rel_path.to_owned(), bytes));
            Ok(())
        }
    }
}
