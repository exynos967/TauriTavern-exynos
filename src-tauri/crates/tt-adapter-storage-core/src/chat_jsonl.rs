//! Chat JSONL grammar for thin import/export codecs and legacy flat migration.
use std::collections::HashMap;
use std::io::BufRead;
use std::ops::Range;

use serde_json::{Map, Value, value::RawValue};

use tt_domain::errors::DomainError;

mod metadata;
pub(crate) use metadata::HeaderMetadata;

const BOM: &[u8] = b"\xef\xbb\xbf";

pub(crate) fn is_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn trim_whitespace_range(bytes: &[u8]) -> Range<usize> {
    let start = bytes
        .iter()
        .position(|&b| !is_whitespace(b))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&b| !is_whitespace(b))
        .map_or(start, |i| i + 1);
    start..end
}

/// One state per document, including BOM-only lines before the header.
#[derive(Default)]
pub(crate) struct RecordPrefix {
    bom_consumed: bool,
    record_seen: bool,
}

impl RecordPrefix {
    /// Locate the record within its original buffer, retaining byte offsets for readers.
    pub(crate) fn normalize(&mut self, line: &[u8]) -> Range<usize> {
        let mut record = trim_whitespace_range(line);
        if !self.record_seen && !self.bom_consumed && line[record.clone()].starts_with(BOM) {
            self.bom_consumed = true;
            let start = record.start + BOM.len();
            let content = trim_whitespace_range(&line[start..record.end]);
            record = start + content.start..start + content.end;
        }
        self.record_seen |= !record.is_empty();
        record
    }
}

fn validate_integrity(value: &Value) -> Result<&str, &'static str> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or("Chat metadata integrity must be a non-empty string")
}

pub(crate) fn validate_metadata_integrity(metadata: &Value) -> Result<Option<&str>, DomainError> {
    metadata
        .get("integrity")
        .map(validate_integrity)
        .transpose()
        // Format errors must not trigger the identity-conflict force-save dialog.
        .map_err(|message| DomainError::InvalidData(message.into()))
}

pub(crate) fn parse_header(bytes: &[u8]) -> Result<Map<String, Value>, DomainError> {
    let header: Map<String, Value> = serde_json::from_slice(bytes).map_err(|error| {
        DomainError::InvalidData(format!("Invalid chat header object: {error}"))
    })?;
    if let Some(metadata) = header.get("chat_metadata") {
        validate_metadata_integrity(metadata)?;
    }
    Ok(header)
}

/// Locate `chat_metadata` without materializing the header's other values.
fn header_metadata(bytes: &[u8]) -> Result<Option<&RawValue>, DomainError> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        DomainError::InvalidData(format!("Chat header is not valid UTF-8: {error}"))
    })?;
    let mut fields: HashMap<String, &RawValue> = serde_json::from_str(text).map_err(|error| {
        DomainError::InvalidData(format!("Invalid chat header object: {error}"))
    })?;
    Ok(fields.remove("chat_metadata"))
}

/// Read identity without materializing the header's unknown metadata or extension values.
pub(crate) fn parse_header_integrity(bytes: &[u8]) -> Result<Option<String>, DomainError> {
    match header_metadata(bytes)? {
        Some(metadata) => parse_metadata_integrity(metadata),
        None => Ok(None),
    }
}

/// The stored `chat_metadata` text, from a header whose identity is valid.
pub(crate) fn parse_header_metadata(bytes: &[u8]) -> Result<Option<&RawValue>, DomainError> {
    let metadata = header_metadata(bytes)?;
    if let Some(metadata) = metadata {
        parse_metadata_integrity(metadata)?;
    }
    Ok(metadata)
}

pub(crate) fn parse_metadata_integrity(metadata: &RawValue) -> Result<Option<String>, DomainError> {
    if !metadata.get().starts_with('{') {
        return Ok(None);
    }
    let metadata: HeaderMetadata = serde_json::from_str(metadata.get())
        .map_err(|error| DomainError::InvalidData(format!("Invalid chat metadata: {error}")))?;
    Ok(metadata.integrity)
}

pub(crate) fn parse_record(bytes: &[u8]) -> Result<Value, DomainError> {
    serde_json::from_slice::<Map<String, Value>>(bytes)
        .map(Value::Object)
        .map_err(|error| DomainError::InvalidData(format!("Invalid chat record object: {error}")))
}

fn read_error(error: std::io::Error) -> DomainError {
    DomainError::InternalError(format!("Failed to read chat header: {error}"))
}

/// Locate the first record; the caller parses it into its required representation once.
/// The returned offset includes skipped preamble and the header's terminating newline.
/// The same reader remains positioned at the body, including any buffered bytes.
pub(crate) fn read_header_record(
    reader: &mut impl BufRead,
) -> Result<Option<(Vec<u8>, u64)>, DomainError> {
    let mut prefix = RecordPrefix::default();
    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        bytes.clear();
        let len = reader.read_until(b'\n', &mut bytes).map_err(read_error)?;
        if len == 0 {
            return Ok(None);
        }
        offset += len as u64;
        let record = prefix.normalize(&bytes);
        if !record.is_empty() {
            bytes.truncate(record.end);
            bytes.drain(..record.start);
            return Ok(Some((bytes, offset)));
        }
    }
}
