use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64, write::EncoderWriter};
use serde_json::Value;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, Write};
use std::path::Path;
use std::sync::Arc;
use tt_adapter_storage_core::file_system::write_file_blocking;
use tt_adapter_storage_core::png_metadata::{
    PNG_SIGNATURE, read_preferred_text_chunk, replace_text_chunks, write_text_chunk,
};
pub use tt_adapter_storage_core::png_metadata::{TextChunk, read_text_chunks_from_png};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_ports::avatar_images::AvatarImageProcessor;
use tt_ports::external_import::CharacterCardEmbedder;

use crate::blocking::run_blocking;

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

/// Streaming reader: V3 takes precedence; once found, unrelated metadata cannot invalidate the card.
pub fn read_character_data_from_png_reader(
    source: impl Read + Seek,
) -> Result<String, DomainError> {
    let chunk =
        read_preferred_text_chunk(source, &[CHUNK_NAME_V3, CHUNK_NAME_V2])?.ok_or_else(|| {
            DomainError::InvalidData("PNG metadata does not contain character data".into())
        })?;
    decode_base64(chunk.text)
}

/// V3 takes precedence; once found, unrelated metadata cannot invalidate the card.
pub fn read_character_data_from_png(image_data: &[u8]) -> Result<String, DomainError> {
    read_character_data_from_png_reader(Cursor::new(image_data))
}

/// Classifies in-memory PNG bytes into card JSON, pure avatar, or corrupt card.
pub fn read_character_data_from_png_classified(image_data: &[u8]) -> CharacterPngReadOutcome {
    match read_preferred_text_chunk(Cursor::new(image_data), &[CHUNK_NAME_V3, CHUNK_NAME_V2]) {
        Ok(Some(chunk)) => match decode_base64(chunk.text) {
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
    run_blocking(move || read_character_data_from_png_reader(open_png(&path)?)).await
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
    run_blocking(move || {
        let file = File::open(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                DomainError::NotFound(format!("Character PNG not found: {}", path.display()))
            } else {
                DomainError::InternalError(format!(
                    "Failed to open character PNG {}: {error}",
                    path.display()
                ))
            }
        })?;
        match read_preferred_text_chunk(file, &[CHUNK_NAME_V3, CHUNK_NAME_V2]) {
            Ok(Some(chunk)) => match decode_base64(chunk.text) {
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
}

/// Streams character data into PNG metadata on `output`.
///
/// Performs a chunk-level rewrite: preserves all existing chunks except the character metadata
/// chunks (`chara` / `ccv3`), and streams new `tEXt` metadata directly before `IEND` without
/// building intermediate Base64 or V3 JSON buffers.
pub fn write_character_data_to_png_writer(
    image: impl Read + Seek,
    card_json: &str,
    output: &mut dyn Write,
) -> Result<(), DomainError> {
    replace_text_chunks(image, &[CHUNK_NAME_V2, CHUNK_NAME_V3], output, |output| {
        write_card_chunk(output, CHUNK_NAME_V2, |output| {
            output.write_all(card_json.as_bytes())
        })?;
        match v3_card(card_json) {
            Some(card) => write_card_chunk(output, CHUNK_NAME_V3, |output| {
                Ok(serde_json::to_writer(output, &card)?)
            }),
            None => Ok(()),
        }
    })
}

/// Writes character data to in-memory PNG bytes.
///
/// Convenience wrapper over [`write_character_data_to_png_writer`] for byte-slice callers.
pub fn write_character_data_to_png(
    image_data: &[u8],
    character_data: &str,
) -> Result<Vec<u8>, DomainError> {
    tracing::debug!("Writing character data to PNG");
    let mut output = Vec::with_capacity(estimated_card_png_len(
        image_data.len(),
        character_data.len(),
    ));
    write_character_data_to_png_writer(Cursor::new(image_data), character_data, &mut output)?;
    Ok(output)
}

pub(crate) fn estimated_card_png_len(image_len: usize, card_json_len: usize) -> usize {
    let chunks = base64::encoded_len(card_json_len, true)
        .and_then(|len| len.checked_mul(2))
        .and_then(|len| len.checked_add(64))
        .unwrap_or(0);
    image_len.saturating_add(chunks)
}

/// Strips embedded SillyTavern character metadata chunks (`chara` / `ccv3` across
/// `tEXt`, `zTXt`, and `iTXt`) from PNG bytes, returning a pure avatar PNG.
pub fn strip_character_data_from_png(image_data: &[u8]) -> Result<Vec<u8>, DomainError> {
    let mut pure_avatar = Vec::new();
    replace_text_chunks(
        Cursor::new(image_data),
        &[CHUNK_NAME_V2, CHUNK_NAME_V3],
        &mut pure_avatar,
        |_| Ok(()),
    )?;
    Ok(pure_avatar)
}

/// Streams a PNG file from disk and strips embedded SillyTavern character metadata chunks
/// (`chara` / `ccv3` across `tEXt`, `zTXt`, and `iTXt`) without reading skipped metadata into RAM.
pub async fn strip_character_data_from_png_file(path: &Path) -> Result<Vec<u8>, DomainError> {
    let path = path.to_path_buf();
    run_blocking(move || {
        let mut pure_avatar = Vec::new();
        replace_text_chunks(
            open_png(&path)?,
            &[CHUNK_NAME_V2, CHUNK_NAME_V3],
            &mut pure_avatar,
            |_| Ok(()),
        )?;
        Ok(pure_avatar)
    })
    .await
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
    async fn embed(&self, image: &Path, card_json: String) -> Result<(), DomainError> {
        let image_data = tokio::fs::read(image).await.map_err(|error| {
            DomainError::InternalError(format!("Failed to read card image: {error}"))
        })?;
        let png = self.avatar_images.process(image_data, None).await?;
        let path = image.to_path_buf();
        run_blocking(move || {
            write_file_blocking(&path, |output| {
                write_character_data_to_png_writer(Cursor::new(&png), &card_json, output)
            })
        })
        .await
    }
}

/// Runs `write_card` twice: a chunk declares its length before its data.
fn write_card_chunk(
    output: &mut dyn Write,
    keyword: &str,
    write_card: impl Fn(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let mut card_length = ByteCount(0);
    write_card(&mut card_length)?;
    let length = base64::encoded_len(card_length.0, true)
        .ok_or_else(|| io::Error::other("Character card is too large"))?;
    write_text_chunk(output, keyword, length, |output| {
        let mut encoder = EncoderWriter::new(output, &BASE64);
        write_card(&mut encoder)?;
        encoder.finish()?;
        Ok(())
    })
}

struct ByteCount(usize);

impl Write for ByteCount {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(data.len())
            .ok_or_else(|| io::Error::other("Character card is too large"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn v3_card(card_json: &str) -> Option<JsonDocument> {
    let mut card = JsonDocument::parse(card_json.as_bytes()).ok()?;
    card.set("spec", &Value::from("chara_card_v3"));
    card.set("spec_version", &Value::from("3.0"));
    Some(card)
}

fn decode_base64(data: String) -> Result<String, DomainError> {
    let bytes = BASE64
        .decode(data.trim())
        .map_err(|e| DomainError::InvalidData(format!("Failed to decode base64: {}", e)))?;

    String::from_utf8(bytes)
        .map_err(|e| DomainError::InvalidData(format!("Failed to convert from UTF-8: {}", e)))
}

fn open_png(path: &Path) -> Result<File, DomainError> {
    File::open(path)
        .map_err(|error| DomainError::file_io("Open image", path.display().to_string(), error))
}

#[cfg(test)]
mod tests {
    use super::{
        BASE64, CharacterPngReadOutcome, read_character_data_from_png,
        read_character_data_from_png_file, read_character_data_from_png_file_classified,
        read_text_chunks_from_png, strip_character_data_from_png,
        strip_character_data_from_png_file, write_character_data_to_png,
        write_character_data_to_png_writer,
    };
    use base64::Engine as _;
    use flate2::{Compression, write::ZlibEncoder};
    use image::{DynamicImage, ImageFormat, RgbaImage};
    use serde_json::Value;
    use std::io::{Cursor, Write};
    use std::path::Path;
    use tokio::fs;
    use tt_adapter_storage_core::png_metadata::{
        CHUNK_TYPE_IEND, CHUNK_TYPE_ITXT, CHUNK_TYPE_TEXT, CHUNK_TYPE_ZTXT, PNG_SIGNATURE,
        replace_text_chunks, write_chunk,
    };
    use tt_domain::errors::DomainError;

    fn build_minimal_png() -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::new(1, 1));
        let mut output = Vec::new();
        let mut cursor = Cursor::new(&mut output);
        image
            .write_to(&mut cursor, ImageFormat::Png)
            .expect("should build png");
        output
    }

    async fn read_streamed_temp(dir: &Path, png: &[u8]) -> Result<String, DomainError> {
        let path = dir.join("card.png");

        fs::write(&path, png).await.expect("write png");
        read_character_data_from_png_file(&path).await
    }

    fn inject_raw_chunks_before_iend(base_png: &[u8], raw_chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut png = Vec::new();
        replace_text_chunks(Cursor::new(base_png), &[], &mut png, |output| {
            raw_chunks
                .iter()
                .try_for_each(|chunk| output.write_all(chunk))
        })
        .expect("inject chunks");
        png
    }

    fn encode_base64(text: impl AsRef<[u8]>) -> String {
        BASE64.encode(text)
    }

    fn raw_chunk(chunk_type: [u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = Vec::new();
        write_chunk(&mut chunk, chunk_type, data).expect("write chunk");
        chunk
    }

    fn build_text_chunk(keyword: &str, text: &str) -> Vec<u8> {
        raw_chunk(CHUNK_TYPE_TEXT, format!("{keyword}\0{text}").as_bytes())
    }

    fn list_chunk_types(png: &[u8]) -> Vec<[u8; 4]> {
        assert!(png.starts_with(&PNG_SIGNATURE));
        let mut offset = PNG_SIGNATURE.len();
        let mut types = Vec::new();
        while offset + 8 <= png.len() {
            let len = u32::from_be_bytes(png[offset..offset + 4].try_into().unwrap()) as usize;
            let chunk_type: [u8; 4] = png[offset + 4..offset + 8].try_into().unwrap();
            types.push(chunk_type);
            offset += 12 + len;
        }
        types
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

        raw_chunk(CHUNK_TYPE_ZTXT, &data)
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

        raw_chunk(CHUNK_TYPE_ITXT, &data)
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
        let preferred = build_text_chunk("ccv3", &encode_base64(json));
        let broken = raw_chunk(CHUNK_TYPE_ZTXT, b"chara\0\0broken");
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

        let first_chunk = build_text_chunk("chara", &encode_base64(old_json));
        let second_chunk = build_text_chunk("chara", &encode_base64(new_json));

        let png_with_duplicates =
            inject_raw_chunks_before_iend(&base_png, &[first_chunk, second_chunk]);

        let decoded =
            read_character_data_from_png(&png_with_duplicates).expect("read should succeed");
        let parsed: Value = serde_json::from_str(&decoded).expect("valid json");

        assert_eq!(parsed.get("chat").and_then(Value::as_str), Some("old-chat"));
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

        let chunk_types = list_chunk_types(&stripped);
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

    #[tokio::test]
    async fn strip_file_matches_in_memory_strip_and_classified_file_reader_preserves_outcomes() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let base_png = build_minimal_png();
        let json = r#"{"spec":"chara_card_v3","spec_version":"3.0","name":"StreamedFile"}"#;
        let card_png = write_character_data_to_png(&base_png, json).expect("embed card");

        let card_path = temp.path().join("card.png");
        fs::write(&card_path, &card_png).await.expect("write card");
        let stripped_from_file = strip_character_data_from_png_file(&card_path)
            .await
            .expect("stream strip from file");
        assert_eq!(
            stripped_from_file,
            strip_character_data_from_png(&card_png).expect("in-memory strip")
        );
        assert_eq!(
            read_character_data_from_png_file_classified(&card_path)
                .await
                .expect("classify card"),
            CharacterPngReadOutcome::CardJson(json.to_string())
        );

        let pure_path = temp.path().join("pure.png");
        fs::write(&pure_path, &stripped_from_file)
            .await
            .expect("write pure avatar");
        assert_eq!(
            read_character_data_from_png_file_classified(&pure_path)
                .await
                .expect("classify pure avatar"),
            CharacterPngReadOutcome::PureAvatar
        );

        let corrupt_path = temp.path().join("corrupt.png");
        fs::write(&corrupt_path, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0aIDAT\x01")
            .await
            .expect("write corrupt png");
        assert!(matches!(
            read_character_data_from_png_file_classified(&corrupt_path)
                .await
                .expect("classify corrupt png"),
            CharacterPngReadOutcome::CorruptCard(_)
        ));

        let missing_err =
            read_character_data_from_png_file_classified(&temp.path().join("missing.png"))
                .await
                .expect_err("missing file must return NotFound");
        assert!(matches!(missing_err, DomainError::NotFound(_)));
    }

    #[test]
    fn write_character_data_to_png_direct_v3_encoding_is_byte_identical_for_compact_pretty_and_v2()
    {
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
            let mut streamed = Vec::new();
            write_character_data_to_png_writer(Cursor::new(&base_png), card_json, &mut streamed)
                .expect(label);
            assert_eq!(
                actual, streamed,
                "byte-slice and streaming writers must be identical for {label}"
            );

            // Reference implementation using explicit JsonDocument serialization + raw chunks.
            let mut card = super::JsonDocument::parse(card_json.as_bytes()).unwrap();
            card.set("spec", &Value::from("chara_card_v3"));
            card.set("spec_version", &Value::from("3.0"));
            let v2_chunk = build_text_chunk("chara", &encode_base64(card_json));
            let v3_chunk = build_text_chunk("ccv3", &encode_base64(card.to_vec()));
            let mut expected = Vec::new();
            replace_text_chunks(
                Cursor::new(&base_png),
                &["chara", "ccv3"],
                &mut expected,
                |output| {
                    output.write_all(&v2_chunk)?;
                    output.write_all(&v3_chunk)
                },
            )
            .unwrap();

            assert_eq!(
                actual, expected,
                "write_character_data_to_png must remain byte-identical for {label}"
            );
        }
    }
}
