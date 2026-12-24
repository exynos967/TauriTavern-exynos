use image::DynamicImage;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::SystemTime;
use tokio::fs;
use tokio::io::AsyncReadExt;

use tt_adapter_storage_core::file_system::{replace_file_blocking, unique_temp_path};
use tt_domain::errors::DomainError;

const ANIMATED_EXTENSIONS: &[&str] = &[".apng", ".mp4", ".webm", ".avi", ".mkv", ".flv", ".gif"];
const THUMBNAIL_CACHE_SCHEMA: &[u8] = b"thumbnail-jpeg-v3\0";
const JPEG_SOI_APP0_PREFIX: [u8; 4] = [0xff, 0xd8, 0xff, 0xe0];
const JPEG_COM_MARKER: [u8; 2] = [0xff, 0xfe];

/// Per-thumbnail-path singleflight map so concurrent cold misses decode once without serializing reads or unrelated keys.
static THUMBNAIL_GENERATION_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
    OnceLock::new();

fn acquire_thumbnail_generation_lock(thumbnail_path: &Path) -> Result<Arc<Mutex<()>>, DomainError> {
    let table = THUMBNAIL_GENERATION_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().map_err(|_| {
        DomainError::InternalError("Thumbnail singleflight lock table is poisoned".to_string())
    })?;
    if let Some(existing) = guard.get(thumbnail_path).and_then(Weak::upgrade) {
        return Ok(existing);
    }
    // Opportunistically prune dead weak entries so the table stays bounded to active generations.
    if guard.len() >= 64 {
        guard.retain(|_, weak| weak.strong_count() > 0);
    }
    let lock = Arc::new(Mutex::new(()));
    guard.insert(thumbnail_path.to_path_buf(), Arc::downgrade(&lock));
    Ok(lock)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailResizeMode {
    PreserveArea,
    Cover,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailConfig {
    pub width: u32,
    pub height: u32,
    pub quality: u8,
    pub resize_mode: ThumbnailResizeMode,
}

#[derive(Debug)]
pub enum OpenThumbnailSource {
    Original(File),
    CachedJpeg(File),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ThumbnailSourceSnapshot {
    pub content_length: u64,
    pub last_modified: SystemTime,
}

pub(crate) fn thumbnail_cache_identity(source_revision: &[u8], config: ThumbnailConfig) -> Vec<u8> {
    let mut identity = Vec::with_capacity(source_revision.len() + 32);
    identity.extend_from_slice(THUMBNAIL_CACHE_SCHEMA);
    identity.extend_from_slice(&config.width.max(1).to_be_bytes());
    identity.extend_from_slice(&config.height.max(1).to_be_bytes());
    identity.push(config.quality.clamp(1, 100));
    identity.push(match config.resize_mode {
        ThumbnailResizeMode::PreserveArea => 0,
        ThumbnailResizeMode::Cover => 1,
    });
    identity.extend_from_slice(source_revision);
    identity
}

fn jpeg_comment_length(cache_identity: &[u8]) -> Result<u16, DomainError> {
    u16::try_from(cache_identity.len() + 2).map_err(|_| {
        DomainError::InternalError("Thumbnail cache identity exceeds JPEG COM capacity".to_string())
    })
}

fn jpeg_com_insert_offset(jpeg: &[u8]) -> Result<usize, DomainError> {
    let Some(header) = jpeg.get(..6) else {
        return Err(DomainError::InternalError(
            "JPEG encoder returned a truncated thumbnail".to_string(),
        ));
    };
    if header[..4] != JPEG_SOI_APP0_PREFIX {
        return Err(DomainError::InternalError(
            "JPEG encoder returned an unexpected header".to_string(),
        ));
    }

    let app0_length = usize::from(u16::from_be_bytes([header[4], header[5]]));
    let insert_at = 4usize.checked_add(app0_length).ok_or_else(|| {
        DomainError::InternalError("JPEG APP0 segment length overflowed".to_string())
    })?;
    if app0_length < 2 || insert_at > jpeg.len() {
        return Err(DomainError::InternalError(
            "JPEG encoder returned an invalid APP0 segment".to_string(),
        ));
    }

    Ok(insert_at)
}

fn extension_lowercase(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn is_apng_header(buffer: &[u8]) -> bool {
    buffer.windows(4).any(|chunk| chunk == b"acTL")
}

fn is_animated_webp_header(buffer: &[u8]) -> bool {
    buffer.starts_with(b"RIFF")
        && buffer.get(8..16) == Some(b"WEBPVP8X")
        && buffer.get(20).is_some_and(|flags| flags & 0b10 != 0)
}

async fn read_image_header(path: &Path) -> Result<Vec<u8>, DomainError> {
    let mut file = fs::File::open(path)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => {
                DomainError::NotFound(format!("Source image not found: {}", path.display()))
            }
            _ => DomainError::InternalError(format!(
                "Failed to inspect image header '{}': {}",
                path.display(),
                error
            )),
        })?;
    let mut header = vec![0u8; 512];
    let read_len = file.read(&mut header).await.map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to inspect image header '{}': {}",
            path.display(),
            error
        ))
    })?;
    header.truncate(read_len);
    Ok(header)
}

fn read_image_header_sync(file: &mut File, path: &Path) -> Result<Vec<u8>, DomainError> {
    file.rewind().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to seek image header '{}': {}",
            path.display(),
            error
        ))
    })?;
    let mut header = vec![0u8; 512];
    let read_len = file.read(&mut header).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to inspect image header '{}': {}",
            path.display(),
            error
        ))
    })?;
    header.truncate(read_len);
    file.rewind().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to rewind image '{}': {}",
            path.display(),
            error
        ))
    })?;

    Ok(header)
}

pub async fn is_animated_image(path: &Path) -> Result<bool, DomainError> {
    let extension = extension_lowercase(path);
    if ANIMATED_EXTENSIONS.contains(&extension.as_str()) {
        return Ok(true);
    }

    if extension == ".png" {
        let header = read_image_header(path).await?;
        return Ok(is_apng_header(&header));
    }

    if extension == ".webp" {
        let header = read_image_header(path).await?;
        return Ok(is_animated_webp_header(&header));
    }

    Ok(false)
}

fn is_animated_image_sync(file: &mut File, path: &Path) -> Result<bool, DomainError> {
    let extension = extension_lowercase(path);
    if ANIMATED_EXTENSIONS.contains(&extension.as_str()) {
        return Ok(true);
    }

    if extension == ".png" {
        let header = read_image_header_sync(file, path)?;
        return Ok(is_apng_header(&header));
    }

    if extension == ".webp" {
        let header = read_image_header_sync(file, path)?;
        return Ok(is_animated_webp_header(&header));
    }

    Ok(false)
}

fn read_exact_or_cache_miss(
    file: &mut File,
    buffer: &mut [u8],
    thumbnail_path: &Path,
) -> Result<bool, DomainError> {
    match file.read_exact(buffer) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(DomainError::InternalError(format!(
            "Failed to inspect thumbnail cache '{}': {}",
            thumbnail_path.display(),
            error
        ))),
    }
}

fn cache_identity_matches(
    file: &mut File,
    thumbnail_path: &Path,
    cache_identity: &[u8],
) -> Result<bool, DomainError> {
    let mut header = [0u8; 6];
    if !read_exact_or_cache_miss(file, &mut header, thumbnail_path)?
        || header[..4] != JPEG_SOI_APP0_PREFIX
    {
        return Ok(false);
    }

    let app0_length = u64::from(u16::from_be_bytes([header[4], header[5]]));
    if app0_length < 2 {
        return Ok(false);
    }
    file.seek(std::io::SeekFrom::Start(4 + app0_length))
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to inspect thumbnail cache '{}': {}",
                thumbnail_path.display(),
                error
            ))
        })?;

    let mut comment_header = [0u8; 4];
    if !read_exact_or_cache_miss(file, &mut comment_header, thumbnail_path)?
        || comment_header[..2] != JPEG_COM_MARKER
        || u16::from_be_bytes([comment_header[2], comment_header[3]])
            != jpeg_comment_length(cache_identity)?
    {
        return Ok(false);
    }

    let mut stored_identity = vec![0u8; cache_identity.len()];
    if !read_exact_or_cache_miss(file, &mut stored_identity, thumbnail_path)?
        || stored_identity != cache_identity
    {
        return Ok(false);
    }

    file.rewind().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to rewind thumbnail cache '{}': {}",
            thumbnail_path.display(),
            error
        ))
    })?;
    Ok(true)
}

fn open_fresh_thumbnail_unlocked(
    thumbnail_path: &Path,
    cache_identity: &[u8],
) -> Result<Option<File>, DomainError> {
    let mut file = match File::open(thumbnail_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(DomainError::InternalError(format!(
                "Failed to open thumbnail cache '{}': {}",
                thumbnail_path.display(),
                error
            )));
        }
    };
    let metadata = file.metadata().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to inspect thumbnail cache '{}': {}",
            thumbnail_path.display(),
            error
        ))
    })?;
    if !metadata.is_file() {
        return Ok(None);
    }
    if !cache_identity_matches(&mut file, thumbnail_path, cache_identity)? {
        return Ok(None);
    }
    Ok(Some(file))
}

fn ensure_source_unchanged(
    original_file: &File,
    original_path: &Path,
    source_snapshot: ThumbnailSourceSnapshot,
) -> Result<(), DomainError> {
    let metadata = original_file.metadata().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to inspect source image '{}': {}",
            original_path.display(),
            error
        ))
    })?;
    let last_modified = metadata.modified().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to read source image mtime '{}': {}",
            original_path.display(),
            error
        ))
    })?;
    if metadata.len() != source_snapshot.content_length
        || last_modified != source_snapshot.last_modified
    {
        return Err(DomainError::InternalError(format!(
            "Source image changed while materializing thumbnail: {}",
            original_path.display()
        )));
    }
    Ok(())
}

fn open_fresh_thumbnail_sync(
    thumbnail_path: &Path,
    cache_identity: &[u8],
) -> Result<Option<File>, DomainError> {
    open_fresh_thumbnail_unlocked(thumbnail_path, cache_identity)
}

fn write_temp_jpeg_with_identity(
    target_path: &Path,
    encoded_jpeg: &[u8],
    cache_identity: &[u8],
) -> Result<PathBuf, DomainError> {
    let insert_at = jpeg_com_insert_offset(encoded_jpeg)?;
    let comment_length = jpeg_comment_length(cache_identity)?;
    let temp_path = unique_temp_path(target_path);
    let mut temp_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to create temporary thumbnail file '{}': {}",
                temp_path.display(),
                error
            ))
        })?;
    let write_result = (|| -> std::io::Result<()> {
        temp_file.write_all(&encoded_jpeg[..insert_at])?;
        temp_file.write_all(&JPEG_COM_MARKER)?;
        temp_file.write_all(&comment_length.to_be_bytes())?;
        temp_file.write_all(cache_identity)?;
        temp_file.write_all(&encoded_jpeg[insert_at..])
    })();
    if let Err(error) = write_result {
        drop(temp_file);
        let _ = std::fs::remove_file(&temp_path);
        return Err(DomainError::InternalError(format!(
            "Failed to write temporary thumbnail file '{}': {}",
            temp_path.display(),
            error
        )));
    }
    Ok(temp_path)
}

/// Never upscale; `Cover` still crops to the recipe's aspect ratio.
fn fit_thumbnail(source: DynamicImage, config: ThumbnailConfig) -> DynamicImage {
    let width = config.width.max(1);
    let height = config.height.max(1);
    let source_width = source.width().max(1);
    let source_height = source.height().max(1);
    match config.resize_mode {
        ThumbnailResizeMode::PreserveArea => {
            let target_area = f64::from(width) * f64::from(height);
            if f64::from(source_width) * f64::from(source_height) <= target_area {
                return source;
            }
            let aspect_ratio = f64::from(source_width) / f64::from(source_height);
            let thumbnail_width = ((target_area * aspect_ratio).sqrt().round() as u32).max(1);
            let thumbnail_height = ((target_area / aspect_ratio).sqrt().round() as u32).max(1);
            source.resize(thumbnail_width, thumbnail_height, FilterType::Triangle)
        }
        ThumbnailResizeMode::Cover => {
            if source_width > width && source_height > height {
                return source.resize_to_fill(width, height, FilterType::Triangle);
            }
            let crop_width = source_width.min(
                ((f64::from(source_height) * f64::from(width) / f64::from(height)).round() as u32)
                    .max(1),
            );
            let crop_height = source_height.min(
                ((f64::from(source_width) * f64::from(height) / f64::from(width)).round() as u32)
                    .max(1),
            );
            source.crop_imm(
                (source_width - crop_width) / 2,
                (source_height - crop_height) / 2,
                crop_width,
                crop_height,
            )
        }
    }
}

fn generate_thumbnail_sync(
    original_file: &mut File,
    original_path: &Path,
    source_snapshot: ThumbnailSourceSnapshot,
    thumbnail_path: &Path,
    config: ThumbnailConfig,
    cache_identity: &[u8],
) -> Result<(), DomainError> {
    let key_lock = acquire_thumbnail_generation_lock(thumbnail_path)?;
    let _singleflight = key_lock.lock().map_err(|_| {
        DomainError::InternalError("Thumbnail singleflight lock is poisoned".to_string())
    })?;

    if open_fresh_thumbnail_unlocked(thumbnail_path, cache_identity)?.is_some() {
        ensure_source_unchanged(original_file, original_path, source_snapshot)?;
        return Ok(());
    }

    ensure_source_unchanged(original_file, original_path, source_snapshot)?;
    original_file.rewind().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to seek source image '{}': {}",
            original_path.display(),
            error
        ))
    })?;
    let expected_len = usize::try_from(source_snapshot.content_length).unwrap_or(0);
    let mut source_bytes = Vec::with_capacity(expected_len);
    (&mut *original_file)
        .take(source_snapshot.content_length.saturating_add(1))
        .read_to_end(&mut source_bytes)
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read source image '{}': {}",
                original_path.display(),
                error
            ))
        })?;
    ensure_source_unchanged(original_file, original_path, source_snapshot)?;
    if source_bytes.len() as u64 != source_snapshot.content_length {
        return Err(DomainError::InternalError(format!(
            "Source image changed while materializing thumbnail: {}",
            original_path.display()
        )));
    }

    let source_image = {
        #[cfg(test)]
        notify_thumbnail_decode_for_test(thumbnail_path);
        image::load_from_memory(&source_bytes).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to decode source image '{}': {}",
                original_path.display(),
                error
            ))
        })?
    };
    drop(source_bytes);

    let thumbnail_image = fit_thumbnail(source_image, config);

    let quality = config.quality.clamp(1, 100);
    let mut encoded = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut encoded, quality);
    encoder.encode_image(&thumbnail_image).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to encode thumbnail for '{}': {}",
            original_path.display(),
            error
        ))
    })?;
    drop(thumbnail_image);

    if let Some(parent) = thumbnail_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to ensure thumbnail directory '{}': {}",
                parent.display(),
                error
            ))
        })?;
    }

    let thumbnail_temp_path =
        write_temp_jpeg_with_identity(thumbnail_path, &encoded, cache_identity)?;
    drop(encoded);

    if open_fresh_thumbnail_unlocked(thumbnail_path, cache_identity)?.is_some() {
        let _ = std::fs::remove_file(thumbnail_temp_path);
        return Ok(());
    }

    if let Err(error) = replace_file_blocking(&thumbnail_temp_path, thumbnail_path) {
        let _ = std::fs::remove_file(&thumbnail_temp_path);
        return Err(error);
    }
    Ok(())
}

pub fn open_thumbnail_or_original_sync(
    mut original_file: File,
    original_path: &Path,
    source_snapshot: ThumbnailSourceSnapshot,
    thumbnail_path: &Path,
    config: ThumbnailConfig,
    cache_identity: &[u8],
    require_generated: bool,
) -> Result<OpenThumbnailSource, DomainError> {
    if !require_generated && is_animated_image_sync(&mut original_file, original_path)? {
        return Ok(OpenThumbnailSource::Original(original_file));
    }

    match open_fresh_thumbnail_sync(thumbnail_path, cache_identity) {
        Ok(Some(file)) => {
            if let Err(error) =
                ensure_source_unchanged(&original_file, original_path, source_snapshot)
            {
                if require_generated {
                    return Err(error);
                }
                tracing::warn!("{}; serving original", error);
                return rewind_original(original_file, original_path);
            }
            return Ok(OpenThumbnailSource::CachedJpeg(file));
        }
        Ok(None) => {}
        Err(error) => {
            if require_generated {
                return Err(error);
            }
            tracing::warn!(
                "Failed to inspect thumbnail cache '{}'; serving original '{}': {}",
                thumbnail_path.display(),
                original_path.display(),
                error
            );
            return rewind_original(original_file, original_path);
        }
    }

    if let Err(error) = generate_thumbnail_sync(
        &mut original_file,
        original_path,
        source_snapshot,
        thumbnail_path,
        config,
        cache_identity,
    ) {
        if require_generated {
            return Err(error);
        }
        tracing::warn!(
            "Failed to materialize thumbnail '{}'; serving original '{}': {}",
            thumbnail_path.display(),
            original_path.display(),
            error
        );
        return rewind_original(original_file, original_path);
    }

    match open_fresh_thumbnail_sync(thumbnail_path, cache_identity) {
        Ok(Some(file)) => return Ok(OpenThumbnailSource::CachedJpeg(file)),
        Ok(None) => {
            let error = DomainError::InternalError(format!(
                "Generated thumbnail cache identity was not committed: {}",
                thumbnail_path.display()
            ));
            if require_generated {
                return Err(error);
            }
            tracing::warn!("{}; serving original '{}'", error, original_path.display());
        }
        Err(error) => {
            if require_generated {
                return Err(error);
            }
            tracing::warn!(
                "Failed to open generated thumbnail '{}'; serving original '{}': {}",
                thumbnail_path.display(),
                original_path.display(),
                error
            );
        }
    }

    rewind_original(original_file, original_path)
}

fn rewind_original(
    mut original_file: File,
    original_path: &Path,
) -> Result<OpenThumbnailSource, DomainError> {
    original_file.rewind().map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to rewind original image '{}': {}",
            original_path.display(),
            error
        ))
    })?;
    Ok(OpenThumbnailSource::Original(original_file))
}

#[cfg(test)]
type ThumbnailDecodeHook = Arc<dyn Fn(&Path) + Send + Sync>;

#[cfg(test)]
static THUMBNAIL_DECODE_HOOK: OnceLock<Mutex<Option<ThumbnailDecodeHook>>> = OnceLock::new();
#[cfg(test)]
static THUMBNAIL_HOOK_SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
fn notify_thumbnail_decode_for_test(thumbnail_path: &Path) {
    let hook = THUMBNAIL_DECODE_HOOK
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    if let Some(hook) = hook {
        hook(thumbnail_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    fn source_snapshot(path: &Path) -> ThumbnailSourceSnapshot {
        let metadata = std::fs::metadata(path).expect("source metadata");
        ThumbnailSourceSnapshot {
            content_length: metadata.len(),
            last_modified: metadata.modified().expect("source mtime"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn thumbnail_generation_does_not_follow_existing_temp_symlink() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let original_path = temp.path().join("source.png");
        let thumbnail_path = temp.path().join("thumb.jpg");
        let old_temp_path = thumbnail_path.with_extension("tmp");
        let outside_path = temp.path().join("outside.txt");

        let image = ImageBuffer::from_pixel(2, 2, Rgb([255u8, 0, 0]));
        image.save(&original_path).expect("write source image");
        std::fs::write(&outside_path, b"keep").expect("write outside target");
        std::os::unix::fs::symlink(&outside_path, &old_temp_path).expect("temp symlink");

        let mut original_file = File::open(&original_path).expect("open source image");
        let config = ThumbnailConfig {
            width: 1,
            height: 1,
            quality: 90,
            resize_mode: ThumbnailResizeMode::Cover,
        };
        let identity = thumbnail_cache_identity(b"source-v1", config);
        generate_thumbnail_sync(
            &mut original_file,
            &original_path,
            source_snapshot(&original_path),
            &thumbnail_path,
            config,
            &identity,
        )
        .expect("generate thumbnail");

        assert_eq!(std::fs::read(&outside_path).expect("read outside"), b"keep");
        assert!(thumbnail_path.is_file());
        let thumbnail_bytes = std::fs::read(&thumbnail_path).expect("read thumbnail");
        image::load_from_memory(&thumbnail_bytes).expect("decode thumbnail with identity comment");
        assert!(
            open_fresh_thumbnail_sync(&thumbnail_path, &identity)
                .expect("open thumbnail cache")
                .is_some()
        );
        assert!(
            open_fresh_thumbnail_sync(&thumbnail_path, b"different identity")
                .expect("inspect mismatched thumbnail cache")
                .is_none()
        );
    }

    #[test]
    fn external_jpeg_without_embedded_identity_is_a_cache_miss() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let thumbnail_path = temp.path().join("thumb.jpg");
        ImageBuffer::from_pixel(2, 2, Rgb([0u8, 0, 255]))
            .save(&thumbnail_path)
            .expect("write external jpeg");

        assert!(
            open_fresh_thumbnail_sync(&thumbnail_path, b"expected identity")
                .expect("inspect external jpeg")
                .is_none()
        );
    }

    #[test]
    fn source_change_prevents_thumbnail_commit() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let original_path = temp.path().join("source.png");
        let thumbnail_path = temp.path().join("thumb.jpg");
        ImageBuffer::from_pixel(2, 2, Rgb([255u8, 0, 0]))
            .save(&original_path)
            .expect("write source image");
        let stale_snapshot = source_snapshot(&original_path);
        ImageBuffer::from_pixel(3, 2, Rgb([0u8, 0, 255]))
            .save(&original_path)
            .expect("replace source image");

        let mut original_file = File::open(&original_path).expect("open replacement source");
        let config = ThumbnailConfig {
            width: 1,
            height: 1,
            quality: 90,
            resize_mode: ThumbnailResizeMode::Cover,
        };
        let error = generate_thumbnail_sync(
            &mut original_file,
            &original_path,
            stale_snapshot,
            &thumbnail_path,
            config,
            &thumbnail_cache_identity(b"stale-source", config),
        )
        .expect_err("changed source must not be cached under a stale identity");

        assert!(error.to_string().contains("Source image changed"));
        assert!(!thumbnail_path.exists());
    }

    #[test]
    fn cache_identity_binds_source_and_effective_recipe() {
        let config = ThumbnailConfig {
            width: 160,
            height: 90,
            quality: 90,
            resize_mode: ThumbnailResizeMode::PreserveArea,
        };
        let original = thumbnail_cache_identity(b"source-a", config);

        assert_ne!(original, thumbnail_cache_identity(b"source-b", config));
        assert_ne!(
            original,
            thumbnail_cache_identity(
                b"source-a",
                ThumbnailConfig {
                    width: 320,
                    ..config
                }
            )
        );
        assert_ne!(
            original,
            thumbnail_cache_identity(
                b"source-a",
                ThumbnailConfig {
                    resize_mode: ThumbnailResizeMode::Cover,
                    ..config
                }
            )
        );
    }

    #[test]
    fn thumbnails_never_enlarge_their_source() {
        let fitted = |width, height, resize_mode| {
            let source = DynamicImage::new_rgb8(width, height);
            let config = ThumbnailConfig {
                width: 512,
                height: 768,
                quality: 90,
                resize_mode,
            };
            let thumbnail = fit_thumbnail(source, config);
            (thumbnail.width(), thumbnail.height())
        };

        assert_eq!(fitted(2000, 3000, ThumbnailResizeMode::Cover), (512, 768));
        assert_eq!(fitted(400, 600, ThumbnailResizeMode::Cover), (400, 600));
        assert_eq!(fitted(900, 600, ThumbnailResizeMode::Cover), (400, 600));
        assert_eq!(fitted(1000, 700, ThumbnailResizeMode::Cover), (467, 700));
        assert_eq!(
            fitted(300, 300, ThumbnailResizeMode::PreserveArea),
            (300, 300)
        );
        assert_eq!(
            fitted(1600, 2400, ThumbnailResizeMode::PreserveArea),
            (512, 768)
        );
    }

    #[test]
    fn animated_webp_detection_uses_the_vp8x_feature_flag() {
        let mut header = vec![0u8; 512];
        header[..4].copy_from_slice(b"RIFF");
        header[8..16].copy_from_slice(b"WEBPVP8X");
        header[20] = 0b10;

        assert!(is_animated_webp_header(&header));
        header[20] = 0;
        assert!(!is_animated_webp_header(&header));
    }

    #[test]
    fn concurrent_cold_thumbnail_requests_singleflight_and_decode_exactly_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _serial = THUMBNAIL_HOOK_SERIAL.lock().unwrap();

        let temp = tempfile::tempdir().expect("create temp dir");
        let original_path = temp.path().join("source.png");
        let thumbnail_path = temp.path().join("thumb.jpg");
        ImageBuffer::from_pixel(32, 32, Rgb([20u8, 120, 220]))
            .save(&original_path)
            .expect("write source image");
        let snapshot = source_snapshot(&original_path);
        let config = ThumbnailConfig {
            width: 16,
            height: 16,
            quality: 85,
            resize_mode: ThumbnailResizeMode::Cover,
        };
        let identity = Arc::new(thumbnail_cache_identity(b"singleflight-v1", config));

        let decode_calls = Arc::new(AtomicUsize::new(0));
        let tracked_path = thumbnail_path.clone();
        let decode_calls_hook = Arc::clone(&decode_calls);
        *THUMBNAIL_DECODE_HOOK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap() = Some(Arc::new(move |path: &Path| {
            if path == tracked_path {
                decode_calls_hook.fetch_add(1, Ordering::AcqRel);
            }
        }));

        let workers = 6;
        let barrier = Arc::new(std::sync::Barrier::new(workers));
        let mut handles = Vec::with_capacity(workers);

        for _ in 0..workers {
            let original_path = original_path.clone();
            let thumbnail_path = thumbnail_path.clone();
            let identity = Arc::clone(&identity);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let original = File::open(&original_path).expect("open source");
                let opened = open_thumbnail_or_original_sync(
                    original,
                    &original_path,
                    snapshot,
                    &thumbnail_path,
                    config,
                    &identity,
                    true,
                )
                .expect("materialize thumbnail");
                matches!(opened, OpenThumbnailSource::CachedJpeg(_))
            }));
        }

        for handle in handles {
            assert!(handle.join().expect("thread join"));
        }
        *THUMBNAIL_DECODE_HOOK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap() = None;

        assert_eq!(
            decode_calls.load(Ordering::Acquire),
            1,
            "6 concurrent cold requests for the same thumbnail must decode exactly once"
        );
        let bytes = std::fs::read(&thumbnail_path).expect("read cached thumbnail");
        image::load_from_memory(&bytes).expect("decode cached jpeg");
    }

    #[test]
    fn distinct_cold_thumbnails_decode_in_parallel_without_global_lock_blocking() {
        let _serial = THUMBNAIL_HOOK_SERIAL.lock().unwrap();
        let temp = tempfile::tempdir().expect("create temp dir");
        let orig_a = temp.path().join("a.png");
        let orig_b = temp.path().join("b.png");
        let thumb_a = temp.path().join("thumb_a.jpg");
        let thumb_b = temp.path().join("thumb_b.jpg");
        ImageBuffer::from_pixel(32, 32, Rgb([200u8, 40, 40]))
            .save(&orig_a)
            .expect("write a");
        ImageBuffer::from_pixel(32, 32, Rgb([40u8, 200, 40]))
            .save(&orig_b)
            .expect("write b");

        let config = ThumbnailConfig {
            width: 16,
            height: 16,
            quality: 85,
            resize_mode: ThumbnailResizeMode::Cover,
        };
        let identity = Arc::new(thumbnail_cache_identity(b"parallel-v1", config));
        // Both distinct thumbnails must reach the decode stage concurrently to pass the barrier.
        let decode_barrier = Arc::new(std::sync::Barrier::new(2));
        let path_a = thumb_a.clone();
        let path_b = thumb_b.clone();
        let barrier_hook = Arc::clone(&decode_barrier);
        *THUMBNAIL_DECODE_HOOK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap() = Some(Arc::new(move |path: &Path| {
            if path == path_a || path == path_b {
                barrier_hook.wait();
            }
        }));

        let snap_a = source_snapshot(&orig_a);
        let snap_b = source_snapshot(&orig_b);
        let id_a = Arc::clone(&identity);
        let id_b = Arc::clone(&identity);
        let h_a = std::thread::spawn(move || {
            let f = File::open(&orig_a).unwrap();
            open_thumbnail_or_original_sync(f, &orig_a, snap_a, &thumb_a, config, &id_a, true)
                .unwrap()
        });
        let h_b = std::thread::spawn(move || {
            let f = File::open(&orig_b).unwrap();
            open_thumbnail_or_original_sync(f, &orig_b, snap_b, &thumb_b, config, &id_b, true)
                .unwrap()
        });

        assert!(matches!(
            h_a.join().unwrap(),
            OpenThumbnailSource::CachedJpeg(_)
        ));
        assert!(matches!(
            h_b.join().unwrap(),
            OpenThumbnailSource::CachedJpeg(_)
        ));
        *THUMBNAIL_DECODE_HOOK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap() = None;
    }

    #[test]
    fn failed_generation_fallback_rewinds_original_cursor_to_zero() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let original_path = temp.path().join("corrupt.png");
        let thumbnail_path = temp.path().join("thumb.jpg");
        let raw_payload = b"not-a-decodable-png-image-payload-must-not-read-zero-bytes";
        std::fs::write(&original_path, raw_payload).expect("write corrupt source");

        let snapshot = source_snapshot(&original_path);
        let config = ThumbnailConfig {
            width: 32,
            height: 32,
            quality: 85,
            resize_mode: ThumbnailResizeMode::Cover,
        };
        let identity = thumbnail_cache_identity(b"corrupt-v1", config);

        let opened = open_thumbnail_or_original_sync(
            File::open(&original_path).expect("open corrupt source"),
            &original_path,
            snapshot,
            &thumbnail_path,
            config,
            &identity,
            false,
        )
        .expect("require_generated=false must fall back to original");

        let OpenThumbnailSource::Original(mut file) = opened else {
            panic!("expected fallback to original file handle");
        };
        assert_eq!(
            file.stream_position().expect("cursor position"),
            0,
            "fallback must rewind original cursor to 0 after failed generation read to EOF"
        );
        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back)
            .expect("read rewound original");
        assert_eq!(read_back, raw_payload);
        assert!(!thumbnail_path.exists());

        let error = open_thumbnail_or_original_sync(
            File::open(&original_path).expect("open corrupt source"),
            &original_path,
            snapshot,
            &thumbnail_path,
            config,
            &identity,
            true,
        )
        .expect_err("require_generated=true must propagate decode failure");
        assert!(
            matches!(&error, DomainError::InternalError(message) if message.contains("Failed to decode source image")),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn stale_source_fallback_rewinds_non_zero_original_cursor() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let original_path = temp.path().join("source.jpg");
        let thumbnail_path = temp.path().join("thumb.jpg");
        ImageBuffer::from_pixel(4, 4, Rgb([10u8, 20, 30]))
            .save(&original_path)
            .expect("write initial source");
        let stale_snapshot = source_snapshot(&original_path);
        let config = ThumbnailConfig {
            width: 2,
            height: 2,
            quality: 85,
            resize_mode: ThumbnailResizeMode::Cover,
        };
        let identity = thumbnail_cache_identity(b"stale-fallback-v1", config);

        // Prime the cached thumbnail for the initial source.
        assert!(matches!(
            open_thumbnail_or_original_sync(
                File::open(&original_path).unwrap(),
                &original_path,
                stale_snapshot,
                &thumbnail_path,
                config,
                &identity,
                true,
            )
            .unwrap(),
            OpenThumbnailSource::CachedJpeg(_)
        ));

        // Replace source with different length so cached thumbnail detects source change.
        ImageBuffer::from_pixel(6, 5, Rgb([200u8, 100, 50]))
            .save(&original_path)
            .expect("replace source");
        let expected_bytes = std::fs::read(&original_path).unwrap();

        let mut handle = File::open(&original_path).unwrap();
        handle.seek(std::io::SeekFrom::Start(8)).unwrap();
        let opened = open_thumbnail_or_original_sync(
            handle,
            &original_path,
            stale_snapshot,
            &thumbnail_path,
            config,
            &identity,
            false,
        )
        .expect("stale source fallback should serve original");

        let OpenThumbnailSource::Original(mut file) = opened else {
            panic!("expected original handle on stale source fallback");
        };
        assert_eq!(file.stream_position().unwrap(), 0);
        let mut actual_bytes = Vec::new();
        file.read_to_end(&mut actual_bytes).unwrap();
        assert_eq!(actual_bytes, expected_bytes);
    }

    #[tokio::test]
    async fn apng_actl_chunk_is_detected_and_bypasses_thumbnail_generation() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let static_png_path = temp.path().join("static.png");
        let apng_path = temp.path().join("animated.png");
        let upper_apng_path = temp.path().join("ANIMATED.PNG");
        let jpg_with_actl_path = temp.path().join("not_apng.jpg");

        ImageBuffer::from_pixel(4, 4, Rgb([12u8, 34, 56]))
            .save(&static_png_path)
            .expect("write static png");
        let static_bytes = std::fs::read(&static_png_path).expect("read static png");

        // PNG signature (8 bytes) + IHDR chunk (4 len + 4 type + 13 data + 4 crc = 25 bytes).
        let ihdr_end = 8 + 25;
        let mut apng_bytes = Vec::with_capacity(static_bytes.len() + 20);
        apng_bytes.extend_from_slice(&static_bytes[..ihdr_end]);
        apng_bytes.extend_from_slice(&8_u32.to_be_bytes());
        apng_bytes.extend_from_slice(b"acTL");
        apng_bytes.extend_from_slice(&2_u32.to_be_bytes());
        apng_bytes.extend_from_slice(&0_u32.to_be_bytes());
        apng_bytes.extend_from_slice(&0_u32.to_be_bytes());
        apng_bytes.extend_from_slice(&static_bytes[ihdr_end..]);

        std::fs::write(&apng_path, &apng_bytes).expect("write apng");
        std::fs::write(&upper_apng_path, &apng_bytes).expect("write uppercase apng");
        std::fs::write(&jpg_with_actl_path, b"\xff\xd8\xff\xe0acTL").expect("write jpg");

        assert!(!is_apng_header(&static_bytes));
        assert!(is_apng_header(&apng_bytes));
        assert!(!is_animated_image(&static_png_path).await.unwrap());
        assert!(is_animated_image(&apng_path).await.unwrap());
        assert!(is_animated_image(&upper_apng_path).await.unwrap());
        assert!(!is_animated_image(&jpg_with_actl_path).await.unwrap());

        let config = ThumbnailConfig {
            width: 2,
            height: 2,
            quality: 85,
            resize_mode: ThumbnailResizeMode::Cover,
        };
        let apng_thumb = temp.path().join("apng_thumb.jpg");
        let opened = open_thumbnail_or_original_sync(
            File::open(&apng_path).unwrap(),
            &apng_path,
            source_snapshot(&apng_path),
            &apng_thumb,
            config,
            &thumbnail_cache_identity(b"apng-v1", config),
            false,
        )
        .expect("apng must fall back to original");
        let OpenThumbnailSource::Original(mut file) = opened else {
            panic!("expected original APNG without thumbnail generation");
        };
        assert_eq!(file.stream_position().unwrap(), 0);
        let mut read_back = Vec::new();
        file.read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, apng_bytes);
        assert!(!apng_thumb.exists());

        let static_thumb = temp.path().join("static_thumb.jpg");
        assert!(matches!(
            open_thumbnail_or_original_sync(
                File::open(&static_png_path).unwrap(),
                &static_png_path,
                source_snapshot(&static_png_path),
                &static_thumb,
                config,
                &thumbnail_cache_identity(b"static-v1", config),
                false,
            )
            .expect("static png must generate thumbnail"),
            OpenThumbnailSource::CachedJpeg(_)
        ));
        assert!(static_thumb.is_file());
    }
}
