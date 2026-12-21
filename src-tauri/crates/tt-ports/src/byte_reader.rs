use async_trait::async_trait;

use tt_domain::errors::DomainError;

/// An opened source. Reads advance this source without reopening its path.
#[async_trait]
pub trait ByteReader: Send {
    /// Reads up to `max_bytes` into an owned buffer; an empty `Vec` signals EOF.
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError>;
}

/// In-memory `ByteReader` backed by an owned byte buffer.
pub struct VecByteReader {
    data: Vec<u8>,
    offset: usize,
}

impl VecByteReader {
    pub fn new(data: Vec<u8>) -> Self {
        Self { data, offset: 0 }
    }
}

#[async_trait]
impl ByteReader for VecByteReader {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError> {
        if self.offset >= self.data.len() || max_bytes == 0 {
            return Ok(Vec::new());
        }
        let end = (self.offset + max_bytes).min(self.data.len());
        let chunk = self.data[self.offset..end].to_vec();
        self.offset = end;
        Ok(chunk)
    }
}
