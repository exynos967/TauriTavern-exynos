use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::Value;
use std::borrow::Cow;
use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::Arc;
#[cfg(test)]
use tt_adapter_storage_core::png_metadata::write_chunk;
#[cfg(test)]
use tt_adapter_storage_core::png_metadata::{
    CHUNK_TYPE_IEND, CHUNK_TYPE_ITXT, CHUNK_TYPE_ZTXT, read_next_png_chunk,
};
use tt_adapter_storage_core::png_metadata::{
    PNG_SIGNATURE, read_preferred_text_chunk, replace_text_chunks, replace_text_chunks_with,
    write_text_chunk,
};
pub use tt_adapter_storage_core::png_metadata::{TextChunk, read_text_chunks_from_png};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_ports::avatar_images::AvatarImageProcessor;
use tt_ports::external_import::CharacterCardEmbedder;

/// PNG text keys used for character data.
const CHUNK_NAME_V2: &str = "chara";
const CHUNK_NAME_V3: &str = "ccv3";

/// Classified result of inspecting a PNG for SillyTavern character card metadata.
///
/// Allows migrations to distinguish provably metadata-free pure avatars and permanently
/// corrupt PNG/JSON payloads from transient I/O errors (which must abort migration).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CharacterPngReadOutcome {
    /// Valid PNG containing decodable character card JSON (`ccv3` or `chara`).
    CardJson(String),
    /// Valid PNG file that provably contains no `chara`/`ccv3` metadata chunks.
    PureAvatar,
    /// File was readable, but PNG structure, text chunk, or base64/UTF-8 payload is malformed.
    CorruptCard(String),
}

/// V3 takes precedence; once found, unrelated metadata cannot invalidate the card.
pub fn read_character_data_from_png(image_data: &[u8]) -> Result<String, DomainError> {
    decode_character_chunk(read_preferred_text_chunk(
        Cursor::new(image_data),
        &[CHUNK_NAME_V3, CHUNK_NAME_V2],
    )?)
}

/// Classifies in-memory PNG bytes into card JSON, pure avatar, or corrupt card.
pub fn read_character_data_from_png_classified(image_data: &[u8]) -> CharacterPngReadOutcome {
    match read_preferred_text_chunk(Cursor::new(image_data), &[CHUNK_NAME_V3, CHUNK_NAME_V2]) {
        Ok(Some(chunk)) => match decode_base64(&chunk.text) {
            Ok(json) => CharacterPngReadOutcome::CardJson(json),
            Err(error) => CharacterPngReadOutcome::CorruptCard(error.to_string()),
        },
        Ok(None) => CharacterPngReadOutcome::PureAvatar,
        Err(error) => CharacterPngReadOutcome::CorruptCard(error.to_string()),
    }
}

/// Read metadata without loading or decoding image pixels.
pub async fn read_character_data_from_png_file(path: &Path) -> Result<String, DomainError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to open character PNG {}: {error}",
                path.display()
            ))
        })?;
        decode_character_chunk(read_preferred_text_chunk(
            file,
            &[CHUNK_NAME_V3, CHUNK_NAME_V2],
        )?)
    })
    .await
    .map_err(|error| DomainError::InternalError(error.to_string()))?
}

/// Classified file reader for legacy character migration (P1-05):
/// - Real filesystem/task I/O failures (other than `NotFound`) return `Err(InternalError)`.
/// - `NotFound` returns `Err(NotFound)`.
/// - Valid PNGs with no `chara`/`ccv3` chunk return `Ok(PureAvatar)`.
/// - Structurally invalid PNGs or corrupt metadata payloads return `Ok(CorruptCard)`.
pub async fn read_character_data_from_png_file_classified(
    path: &Path,
) -> Result<CharacterPngReadOutcome, DomainError> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                DomainError::NotFound(format!("Character PNG not found: {}", path.display()))
            } else {
                DomainError::InternalError(format!(
                    "Failed to open character PNG {}: {error}",
                    path.display()
                ))
            }
        })?;
        match read_preferred_text_chunk(file, &[CHUNK_NAME_V3, CHUNK_NAME_V2]) {
            Ok(Some(chunk)) => match decode_base64(&chunk.text) {
                Ok(json) => Ok(CharacterPngReadOutcome::CardJson(json)),
                Err(error) => Ok(CharacterPngReadOutcome::CorruptCard(error.to_string())),
            },
            Ok(None) => Ok(CharacterPngReadOutcome::PureAvatar),
            Err(DomainError::InvalidData(reason)) => {
                Ok(CharacterPngReadOutcome::CorruptCard(reason))
            }
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(|error| DomainError::InternalError(error.to_string()))?
}

fn decode_character_chunk(chunk: Option<TextChunk>) -> Result<String, DomainError> {
    let chunk = chunk.ok_or_else(|| {
        DomainError::InvalidData("PNG metadata does not contain character data".into())
    })?;
    decode_base64(&chunk.text)
}

/// Writes character data to PNG metadata.
///
/// Performs a chunk-level rewrite: preserves all existing chunks except the character metadata
/// chunks (`tEXt` `chara` / `ccv3`), and injects new metadata before `IEND`.
///
/// Character chunks are emitted as `tEXt`: `chara` (V2) and, when possible, `ccv3` (V3),
/// matching upstream SillyTavern behavior.
pub fn write_character_data_to_png(
    image_data: &[u8],
    character_data: &str,
) -> Result<Vec<u8>, DomainError> {
    tracing::debug!("Writing character data to PNG");

    let v2_payload = encode_base64(character_data);
    let v3_payload = build_v3_payload_or_reuse(character_data, &v2_payload);
    let replacement_len = (12 + CHUNK_NAME_V2.len() + 1 + v2_payload.len())
        + v3_payload
            .as_ref()
            .map_or(0, |payload| 12 + CHUNK_NAME_V3.len() + 1 + payload.len());
    replace_text_chunks_with(
        image_data,
        &[CHUNK_NAME_V2, CHUNK_NAME_V3],
        replacement_len,
        |output| {
            write_text_chunk(output, CHUNK_NAME_V2, &v2_payload);
            if let Some(payload) = v3_payload.as_deref() {
                write_text_chunk(output, CHUNK_NAME_V3, payload);
            }
        },
    )
}

/// Strips embedded SillyTavern character metadata chunks (`chara` / `ccv3` across
/// `tEXt`, `zTXt`, and `iTXt`) from PNG bytes, returning a pure avatar PNG.
pub fn strip_character_data_from_png(image_data: &[u8]) -> Result<Vec<u8>, DomainError> {
    replace_text_chunks(image_data, &[CHUNK_NAME_V2, CHUNK_NAME_V3], &[])
}

pub(crate) fn is_png_bytes(image_data: &[u8]) -> bool {
    image_data.starts_with(&PNG_SIGNATURE)
}

pub struct PngCharacterCardEmbedder {
    avatar_images: Arc<dyn AvatarImageProcessor>,
}

impl PngCharacterCardEmbedder {
    pub fn new(avatar_images: Arc<dyn AvatarImageProcessor>) -> Self {
        Self { avatar_images }
    }
}

#[async_trait]
impl CharacterCardEmbedder for PngCharacterCardEmbedder {
    async fn embed(&self, image: &Path, card_json: &str) -> Result<(), DomainError> {
        let image_data = tokio::fs::read(image).await.map_err(|error| {
            DomainError::InternalError(format!("Failed to read card image: {error}"))
        })?;
        let png = self.avatar_images.process(image_data, None).await?;
        let card = write_character_data_to_png(&png, card_json)?;
        tokio::fs::write(image, card).await.map_err(|error| {
            DomainError::InternalError(format!("Failed to write character card: {error}"))
        })
    }
}

fn encode_base64(data: impl AsRef<[u8]>) -> String {
    BASE64.encode(data)
}

fn decode_base64(data: &str) -> Result<String, DomainError> {
    let bytes = BASE64
        .decode(data.trim())
        .map_err(|e| DomainError::InvalidData(format!("Failed to decode base64: {}", e)))?;

    String::from_utf8(bytes)
        .map_err(|e| DomainError::InvalidData(format!("Failed to convert from UTF-8: {}", e)))
}

/// Zero-allocation `Write` sink that verifies whether serialized bytes equal `expected`
/// byte-for-byte, letting already-compact V3 character cards reuse the V2 Base64 encoding
/// without allocating a second JSON `Vec<u8>` or running Base64 twice.
struct ByteEqualityWriter<'a> {
    expected: &'a [u8],
    pos: usize,
    matched: bool,
}

impl<'a> ByteEqualityWriter<'a> {
    fn new(expected: &'a [u8]) -> Self {
        Self {
            expected,
            pos: 0,
            matched: true,
        }
    }

    fn is_exact_match(&self) -> bool {
        self.matched && self.pos == self.expected.len()
    }
}

impl Write for ByteEqualityWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.matched {
            let end = self.pos.saturating_add(buf.len());
            if end <= self.expected.len() && &self.expected[self.pos..end] == buf {
                self.pos = end;
            } else {
                self.matched = false;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn build_v3_payload_or_reuse<'a>(
    character_data: &str,
    v2_payload: &'a str,
) -> Option<Cow<'a, str>> {
    let mut card = JsonDocument::parse(character_data.as_bytes()).ok()?;
    let already_v3 = card
        .get_raw("spec")
        .is_some_and(|raw| raw.get() == "\"chara_card_v3\"")
        && card
            .get_raw("spec_version")
            .is_some_and(|raw| raw.get() == "\"3.0\"");
    if already_v3 {
        let mut eq = ByteEqualityWriter::new(character_data.as_bytes());
        if serde_json::to_writer(&mut eq, &card).is_ok() && eq.is_exact_match() {
            return Some(Cow::Borrowed(v2_payload));
        }
        return Some(Cow::Owned(encode_base64(card.to_vec())));
    }
    card.set("spec", &Value::from("chara_card_v3"));
    card.set("spec_version", &Value::from("3.0"));
    Some(Cow::Owned(encode_base64(card.to_vec())))
}

#[cfg(test)]
mod tests {
    use super::{
        CHUNK_TYPE_IEND, CHUNK_TYPE_ITXT, CHUNK_TYPE_ZTXT, PNG_SIGNATURE, decode_base64,
        encode_base64, read_character_data_from_png, read_character_data_from_png_file,
        read_next_png_chunk, read_text_chunks_from_png, strip_character_data_from_png,
        write_character_data_to_png, write_chunk, write_text_chunk,
    };
    use flate2::{Compression, write::ZlibEncoder};
    use image::{DynamicImage, ImageFormat, RgbaImage};
    use serde_json::Value;
    use std::io::{Cursor, Write};
    use std::path::Path;
    use tokio::fs;

    fn build_minimal_png() -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::new(1, 1));
        let mut output = Vec::new();
        let mut cursor = Cursor::new(&mut output);
        image
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("should build png");
        output
    }

    async fn read_streamed_temp(
        dir: &Path,
        png: &[u8],
    ) -> Result<String, tt_domain::errors::DomainError> {
        let path = dir.join("card.png");

        fs::write(&path, png).await.expect("write png");
        read_character_data_from_png_file(&path).await
    }

    fn inject_raw_chunks_before_iend(base_png: &[u8], raw_chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut output = Vec::new();
        output.extend_from_slice(&PNG_SIGNATURE);

        let mut offset = PNG_SIGNATURE.len();
        while let Some(chunk) = read_next_png_chunk(base_png, &mut offset).expect("read chunk") {
            if chunk.chunk_type == CHUNK_TYPE_IEND {
                for extra in raw_chunks {
                    output.extend_from_slice(extra);
                }
                output.extend_from_slice(chunk.raw);
                break;
            }

            output.extend_from_slice(chunk.raw);
        }

        output
    }

    fn build_ztxt_chunk(keyword: &str, text: &str) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(text.as_bytes())
            .expect("compress zTXt payload");
        let compressed = encoder.finish().expect("finish zTXt compression");

        let mut data = Vec::new();
        data.extend_from_slice(keyword.as_bytes());
        data.push(0);
        data.push(0);
        data.extend_from_slice(&compressed);

        let mut chunk = Vec::new();
        write_chunk(&mut chunk, CHUNK_TYPE_ZTXT, &data);
        chunk
    }

    fn build_itxt_chunk(keyword: &str, text: &str) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(keyword.as_bytes());
        data.push(0);
        data.push(0);
        data.push(0);
        data.push(0);
        data.push(0);
        data.extend_from_slice(text.as_bytes());

        let mut chunk = Vec::new();
        write_chunk(&mut chunk, CHUNK_TYPE_ITXT, &data);
        chunk
    }

    #[tokio::test]
    async fn streaming_read_supports_compressed_text_metadata() {
        let base_png = build_minimal_png();
        let json = r#"{"spec":"chara_card_v3","spec_version":"3.0","name":"Streamed"}"#;
        let encoded = encode_base64(json);
        let temp = tempfile::tempdir().expect("create temp dir");

        for chunk in [
            build_ztxt_chunk("ccv3", &encoded),
            build_itxt_chunk("ccv3", &encoded),
        ] {
            let png = inject_raw_chunks_before_iend(&base_png, &[chunk]);
            let streamed = read_streamed_temp(temp.path(), &png)
                .await
                .expect("stream metadata");
            assert_eq!(streamed, json);
        }
    }

    #[tokio::test]
    async fn valid_v3_does_not_decode_later_broken_v2_metadata() {
        let json = r#"{"spec":"chara_card_v3","spec_version":"3.0","name":"Keep"}"#;
        let mut preferred = Vec::new();
        write_text_chunk(&mut preferred, "ccv3", &encode_base64(json));
        let mut broken = Vec::new();
        write_chunk(&mut broken, CHUNK_TYPE_ZTXT, b"chara\0\0broken");
        let png = inject_raw_chunks_before_iend(&build_minimal_png(), &[preferred, broken]);
        let temp = tempfile::tempdir().expect("create temp dir");
        assert_eq!(read_streamed_temp(temp.path(), &png).await.unwrap(), json);
    }

    #[tokio::test]
    async fn streaming_read_rejects_truncated_chunks() {
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&10u32.to_be_bytes());
        png.extend_from_slice(b"IDAT");
        png.extend_from_slice(&[1, 2]);

        let temp = tempfile::tempdir().expect("create temp dir");
        let error = read_streamed_temp(temp.path(), &png)
            .await
            .expect_err("truncated chunk should fail");
        assert!(error.to_string().contains("truncated PNG chunk"), "{error}");
    }

    #[test]
    fn write_replaces_existing_character_metadata_chunks() {
        let base_png = build_minimal_png();
        let first_json =
            r#"{"spec":"chara_card_v2","spec_version":"2.0","name":"Seraphina","chat":"old-chat"}"#;
        let second_json =
            r#"{"spec":"chara_card_v2","spec_version":"2.0","name":"Seraphina","chat":"new-chat"}"#;

        let first_write =
            write_character_data_to_png(&base_png, first_json).expect("first write succeeds");
        let second_write =
            write_character_data_to_png(&first_write, second_json).expect("second write succeeds");

        let text_chunks = read_text_chunks_from_png(&second_write).expect("read text metadata");
        let character_chunks_count = text_chunks
            .iter()
            .filter(|chunk| {
                chunk.keyword.eq_ignore_ascii_case("chara")
                    || chunk.keyword.eq_ignore_ascii_case("ccv3")
            })
            .count();

        // Exactly two metadata chunks should remain: one `chara`, one `ccv3`.
        assert_eq!(character_chunks_count, 2);

        let decoded = read_character_data_from_png(&second_write).expect("read should succeed");
        let parsed: Value = serde_json::from_str(&decoded).expect("valid json");
        assert_eq!(parsed.get("chat").and_then(Value::as_str), Some("new-chat"));
    }

    #[test]
    fn write_removes_existing_character_metadata_from_all_text_chunk_types() {
        let base_png = build_minimal_png();
        let old_json =
            r#"{"spec":"chara_card_v3","spec_version":"3.0","name":"Seraphina","chat":"old-chat"}"#;
        let new_json =
            r#"{"spec":"chara_card_v3","spec_version":"3.0","name":"Seraphina","chat":"new-chat"}"#;
        let old_payload = encode_base64(old_json);

        let png_with_old_metadata = inject_raw_chunks_before_iend(
            &base_png,
            &[
                build_ztxt_chunk("chara", &old_payload),
                build_itxt_chunk("ccv3", &old_payload),
            ],
        );
        let old_decoded =
            read_character_data_from_png(&png_with_old_metadata).expect("read old metadata");
        let old_parsed: Value = serde_json::from_str(&old_decoded).expect("valid old json");
        assert_eq!(
            old_parsed.get("chat").and_then(Value::as_str),
            Some("old-chat")
        );

        let rewritten = write_character_data_to_png(&png_with_old_metadata, new_json)
            .expect("rewrite metadata");
        let decoded = read_character_data_from_png(&rewritten).expect("read new metadata");
        let parsed: Value = serde_json::from_str(&decoded).expect("valid new json");
        assert_eq!(parsed.get("chat").and_then(Value::as_str), Some("new-chat"));

        let text_chunks = read_text_chunks_from_png(&rewritten).expect("read text metadata");
        let character_chunks_count = text_chunks
            .iter()
            .filter(|chunk| {
                chunk.keyword.eq_ignore_ascii_case("chara")
                    || chunk.keyword.eq_ignore_ascii_case("ccv3")
            })
            .count();
        assert_eq!(character_chunks_count, 2);
    }

    #[test]
    fn read_prefers_first_duplicate_metadata_chunk() {
        let base_png = build_minimal_png();
        let old_json =
            r#"{"spec":"chara_card_v2","spec_version":"2.0","name":"Seraphina","chat":"old-chat"}"#;
        let new_json =
            r#"{"spec":"chara_card_v2","spec_version":"2.0","name":"Seraphina","chat":"new-chat"}"#;

        let old_payload = encode_base64(old_json);
        let new_payload = encode_base64(new_json);

        let mut first_chunk = Vec::new();
        write_text_chunk(&mut first_chunk, "chara", &old_payload);
        let mut second_chunk = Vec::new();
        write_text_chunk(&mut second_chunk, "chara", &new_payload);

        let png_with_duplicates =
            inject_raw_chunks_before_iend(&base_png, &[first_chunk, second_chunk]);

        let decoded =
            read_character_data_from_png(&png_with_duplicates).expect("read should succeed");
        let parsed: Value = serde_json::from_str(&decoded).expect("valid json");

        assert_eq!(parsed.get("chat").and_then(Value::as_str), Some("old-chat"));

        // Sanity check: base64 helper roundtrip.
        assert_eq!(
            decode_base64(&encode_base64(new_json)).expect("decode"),
            new_json
        );
    }

    #[test]
    fn read_supports_itxt_metadata() {
        let base_png = build_minimal_png();
        let json = r#"{"spec":"chara_card_v2","spec_version":"2.0","name":"Seraphina"}"#;
        let encoded = encode_base64(json);

        let png_with_itxt =
            inject_raw_chunks_before_iend(&base_png, &[build_itxt_chunk("ccv3", &encoded)]);

        let parsed = read_character_data_from_png(&png_with_itxt).expect("read should succeed");
        let parsed_json: Value = serde_json::from_str(&parsed).expect("valid json");

        assert_eq!(
            parsed_json.get("name").and_then(Value::as_str),
            Some("Seraphina")
        );
    }

    #[test]
    fn strip_removes_chara_and_ccv3_while_preserving_valid_png_chunks() {
        let base_png = build_minimal_png();
        let json = r#"{"spec":"chara_card_v2","spec_version":"2.0","name":"Seraphina"}"#;
        let with_v2_and_v3 =
            write_character_data_to_png(&base_png, json).expect("embed chara + ccv3");
        assert!(read_character_data_from_png(&with_v2_and_v3).is_ok());

        let stripped =
            strip_character_data_from_png(&with_v2_and_v3).expect("strip character chunks");
        assert!(
            read_character_data_from_png(&stripped).is_err(),
            "stripped PNG must not contain character metadata"
        );
        assert!(stripped.starts_with(&PNG_SIGNATURE));

        let mut offset = PNG_SIGNATURE.len();
        let mut chunk_types = Vec::new();
        while let Some(chunk) = read_next_png_chunk(&stripped, &mut offset).expect("read chunk") {
            chunk_types.push(chunk.chunk_type);
        }
        assert!(chunk_types.contains(b"IHDR"), "IHDR preserved");
        assert!(chunk_types.contains(b"IDAT"), "IDAT preserved");
        assert_eq!(chunk_types.last(), Some(&CHUNK_TYPE_IEND), "IEND preserved");
        assert!(
            read_text_chunks_from_png(&stripped)
                .expect("read remaining text chunks")
                .iter()
                .all(|chunk| !chunk.keyword.eq_ignore_ascii_case("chara")
                    && !chunk.keyword.eq_ignore_ascii_case("ccv3"))
        );
        let decoded = image::load_from_memory(&stripped).expect("valid PNG image");
        assert_eq!(decoded.width(), 1);
        assert_eq!(decoded.height(), 1);
    }

    #[test]
    fn write_character_data_to_png_fast_path_is_byte_identical_for_compact_and_pretty_v3_and_v2() {
        let base_png = build_minimal_png();

        for (label, card_json) in [
            (
                "compact-v3",
                r#"{"spec":"chara_card_v3","spec_version":"3.0","name":"Alya","data":{"nested":1}}"#,
            ),
            (
                "pretty-v3",
                "{\n  \"spec\": \"chara_card_v3\",\n  \"spec_version\": \"3.0\",\n  \"name\": \"Alya\"\n}",
            ),
            (
                "compact-v2",
                r#"{"spec":"chara_card_v2","spec_version":"2.0","name":"Alya"}"#,
            ),
        ] {
            let actual = write_character_data_to_png(&base_png, card_json).expect(label);

            // Reference implementation using explicit JsonDocument serialization + replace_text_chunks.
            let mut card = super::JsonDocument::parse(card_json.as_bytes()).unwrap();
            card.set("spec", &Value::from("chara_card_v3"));
            card.set("spec_version", &Value::from("3.0"));
            let mut expected_chunks = Vec::new();
            write_text_chunk(&mut expected_chunks, "chara", &encode_base64(card_json));
            write_text_chunk(&mut expected_chunks, "ccv3", &encode_base64(card.to_vec()));
            let expected =
                super::replace_text_chunks(&base_png, &["chara", "ccv3"], &expected_chunks)
                    .unwrap();

            assert_eq!(
                actual, expected,
                "write_character_data_to_png must remain byte-identical for {label}"
            );
        }
    }
}
