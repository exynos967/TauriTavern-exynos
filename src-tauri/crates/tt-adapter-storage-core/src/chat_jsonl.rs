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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_prefix_and_read_header_strip_leading_bom_and_bom_only_preamble() {
        // BOM directly on header line
        let with_inline_bom = b"\xef\xbb\xbf{\"user_name\":\"You\",\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"mes\":\"hi\"}\n";
        let mut cursor = std::io::Cursor::new(&with_inline_bom[..]);
        let (header, offset) = read_header_record(&mut cursor)
            .expect("read inline BOM header")
            .expect("header present");
        assert_eq!(
            header,
            br#"{"user_name":"You","chat_metadata":{"integrity":"id-1"}}"#
        );
        assert_eq!(
            offset as usize,
            with_inline_bom.iter().position(|&b| b == b'\n').unwrap() + 1
        );

        // BOM-only first line followed by blank line and header
        let with_bom_line =
            b"  \xef\xbb\xbf  \n\r\n  {\"user_name\":\"You\"}  \n{\"mes\":\"after\"}\n";
        let mut cursor2 = std::io::Cursor::new(&with_bom_line[..]);
        let (header2, _) = read_header_record(&mut cursor2)
            .expect("read BOM-only preamble header")
            .expect("header present");
        assert_eq!(header2, br#"{"user_name":"You"}"#);
    }

    #[test]
    fn header_parsers_reject_non_string_or_empty_integrity_and_parse_chat_id_variants() {
        for bad in [
            br#"{"chat_metadata":{"integrity":123}}"#.as_slice(),
            br#"{"chat_metadata":{"integrity":true}}"#.as_slice(),
            br#"{"chat_metadata":{"integrity":null}}"#.as_slice(),
            br#"{"chat_metadata":{"integrity":""}}"#.as_slice(),
        ] {
            assert!(
                matches!(parse_header(bad), Err(DomainError::InvalidData(_))),
                "parse_header should reject {:?}",
                std::str::from_utf8(bad)
            );
            assert!(
                matches!(parse_header_metadata(bad), Err(DomainError::InvalidData(_))),
                "parse_header_metadata should reject {:?}",
                std::str::from_utf8(bad)
            );
            assert!(
                matches!(
                    parse_header_integrity(bad),
                    Err(DomainError::InvalidData(_))
                ),
                "parse_header_integrity should reject {:?}",
                std::str::from_utf8(bad)
            );
        }

        // Valid integer/string chat_id_hash and valid integrity
        let raw_int =
            br#"{"chat_metadata":{"chat_id_hash":987654321,"integrity":"valid-id","extra":{"nested":[1]}}}"#;
        let meta_raw = parse_header_metadata(raw_int)
            .expect("valid header metadata")
            .expect("metadata present");
        let parsed_meta: HeaderMetadata = serde_json::from_str(meta_raw.get()).unwrap();
        assert_eq!(parsed_meta.integrity.as_deref(), Some("valid-id"));
        assert_eq!(parsed_meta.chat_id().unwrap().as_deref(), Some("987654321"));

        let raw_str = br#"{"chat_metadata":{"chat_id_hash":"hash-str"}}"#;
        let parsed_str: HeaderMetadata =
            serde_json::from_str(parse_header_metadata(raw_str).unwrap().unwrap().get()).unwrap();
        assert_eq!(parsed_str.chat_id().unwrap().as_deref(), Some("hash-str"));

        // Non-scalar chat_id_hash yields None rather than failing
        let raw_obj = br#"{"chat_metadata":{"chat_id_hash":{"nested":true}}}"#;
        let parsed_obj: HeaderMetadata =
            serde_json::from_str(parse_header_metadata(raw_obj).unwrap().unwrap().get()).unwrap();
        assert_eq!(parsed_obj.chat_id().unwrap(), None);
    }
}
