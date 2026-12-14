use async_trait::async_trait;

use tt_domain::errors::DomainError;

/// An opened source. Reads advance this source without reopening its path.
#[async_trait]
pub trait ByteReader: Send {
    /// Reads up to `max_bytes` into an owned buffer; an empty `Vec` signals EOF.
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError>;
}
