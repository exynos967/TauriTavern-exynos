//! Render transparent wallpaper strips behind native system bars.
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use image::{
    DynamicImage, GenericImageView, ImageDecoder, ImageFormat, ImageReader, Rgba, RgbaImage,
};
use tt_contracts::{
    client_asset_paths::parse_user_data_asset_request_path,
    window_layout::{WindowSnapshot, WindowWallpaper},
};
use tt_domain::errors::DomainError;
use tt_ports::host_resource::{
    HostResourceAssetStore, HostResourceSourceRequest, HostResourceStoreError,
};

pub struct WindowBackdropRenderer {
    resources: Arc<dyn HostResourceAssetStore>,
    render_lock: Arc<tokio::sync::Mutex<()>>,
    latest_ticket: Arc<AtomicU64>,
}

pub struct BackdropStrip {
    pub edge: StripEdge,
    /// Mean premultiplied sRGB and alpha, all in 0..1, including transparent pixels.
    pub average: [f32; 4],
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StripEdge {
    Top,
    Bottom,
    Left,
    Right,
}

impl WindowBackdropRenderer {
    pub fn new(resources: Arc<dyn HostResourceAssetStore>) -> Self {
        Self {
            resources,
            render_lock: Arc::new(tokio::sync::Mutex::new(())),
            latest_ticket: Arc::new(AtomicU64::new(0)),
        }
    }

    pub async fn render(
        &self,
        window: WindowSnapshot,
        wallpaper: WindowWallpaper,
    ) -> Result<Vec<BackdropStrip>, DomainError> {
        let guard = self.render_lock.clone().lock_owned().await;
        let resources = self.resources.clone();
        tokio::task::spawn_blocking(move || {
            // The blocking task owns the guard even if its async caller is dropped.
            let _guard = guard;
            render(resources.as_ref(), &window, &wallpaper)
        })
        .await
        .map_err(|error| internal(format!("render task: {error}")))?
    }

    /// Renders the backdrop only if no newer request arrived while waiting for the decode lock.
    pub async fn render_if_latest(
        &self,
        window: WindowSnapshot,
        wallpaper: WindowWallpaper,
    ) -> Result<Option<Vec<BackdropStrip>>, DomainError> {
        let ticket = self.latest_ticket.fetch_add(1, Ordering::AcqRel) + 1;
        let guard = self.render_lock.clone().lock_owned().await;
        if self.latest_ticket.load(Ordering::Acquire) != ticket {
            return Ok(None);
        }
        let resources = self.resources.clone();
        let latest = Arc::clone(&self.latest_ticket);
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            if latest.load(Ordering::Acquire) != ticket {
                return Ok(None);
            }
            render(resources.as_ref(), &window, &wallpaper).map(Some)
        })
        .await
        .map_err(|error| internal(format!("render task: {error}")))?
    }
}

fn failure(message: impl std::fmt::Display) -> DomainError {
    DomainError::InvalidData(format!("Window backdrop: {message}"))
}

fn render(
    resources: &dyn HostResourceAssetStore,
    window: &WindowSnapshot,
    wallpaper: &WindowWallpaper,
) -> Result<Vec<BackdropStrip>, DomainError> {
    let inset = window.insets;
    if window.width == 0
        || window.height == 0
        || !window.scale.is_finite()
        || window.scale <= 0.0
        || u64::from(inset.left) + u64::from(inset.right) > u64::from(window.width)
        || u64::from(inset.top) + u64::from(inset.bottom) > u64::from(window.height)
    {
        return Err(failure("invalid window geometry"));
    }
    let rects = [
        (StripEdge::Top, 0, 0, window.width, inset.top),
        (
            StripEdge::Bottom,
            0,
            window.height - inset.bottom,
            window.width,
            inset.bottom,
        ),
        (
            StripEdge::Left,
            0,
            inset.top,
            inset.left,
            window.height - inset.top - inset.bottom,
        ),
        (
            StripEdge::Right,
            window.width - inset.right,
            inset.top,
            inset.right,
            window.height - inset.top - inset.bottom,
        ),
    ];
    let Some(path) = &wallpaper.resource_path else {
        return Ok(Vec::new());
    };
    if rects
        .iter()
        .all(|(_, _, _, width, height)| *width == 0 || *height == 0)
    {
        return Ok(Vec::new());
    }
    let asset = parse_user_data_asset_request_path(path)
        .map_err(|error| failure(format!("invalid resource path: {error:?}")))?
        .ok_or_else(|| failure("unsupported background resource"))?;
    let bytes = resources
        .open(HostResourceSourceRequest::UserData {
            kind: asset.kind,
            relative_path: &asset.relative_path,
        })
        .and_then(|resource| resource.read(None))
        .map_err(|error| match error {
            HostResourceStoreError::NotFound(message) => DomainError::NotFound(message),
            HostResourceStoreError::Forbidden(message) => failure(message),
            HostResourceStoreError::Internal(message) => internal(message),
        })?;
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(failure)?
        .into_decoder()
        .map_err(failure)?;
    let orientation = decoder.orientation().map_err(failure)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(failure)?;
    image.apply_orientation(orientation);
    let area = [
        window.width as f64 / window.scale,
        window.height as f64 / window.scale,
    ];
    let intrinsic = [image.width() as f64, image.height() as f64];
    let size = background_size(&wallpaper.size, area, intrinsic)?;
    let position: Vec<_> = wallpaper.position.split_whitespace().collect();
    if position.len() != 2 {
        return Err(failure("unsupported background-position"));
    }
    let origin = [
        length(position[0], area[0] - size[0])?,
        length(position[1], area[1] - size[1])?,
    ];
    let mut strips = Vec::new();
    for (edge, x, y, width, height) in rects {
        if width == 0 || height == 0 {
            continue;
        }
        let (strip, average) =
            paint_strip(&image, (x, y, width, height), window.scale, size, origin);
        let mut png = Cursor::new(Vec::new());
        strip
            .write_to(&mut png, ImageFormat::Png)
            .map_err(|error| internal(format!("encode strip PNG: {error}")))?;
        strips.push(BackdropStrip {
            edge,
            average,
            x,
            y,
            width,
            height,
            png: png.into_inner(),
        });
    }
    Ok(strips)
}

fn internal(message: impl std::fmt::Display) -> DomainError {
    DomainError::InternalError(format!("Window backdrop: {message}"))
}

// Browsers interpolate premultiplied color. Convert only the sampled pixels so
// transparent edges match CSS without allocating a second full-size image.
struct PremultipliedImage<'a>(&'a DynamicImage);

impl GenericImageView for PremultipliedImage<'_> {
    type Pixel = Rgba<f32>;

    fn dimensions(&self) -> (u32, u32) {
        self.0.dimensions()
    }

    fn get_pixel(&self, x: u32, y: u32) -> Self::Pixel {
        let Rgba([r, g, b, a]) = self.0.get_pixel(x, y);
        let alpha = f32::from(a) / 255.0;
        Rgba([
            f32::from(r) * alpha,
            f32::from(g) * alpha,
            f32::from(b) * alpha,
            alpha,
        ])
    }
}

fn paint_strip(
    image: &DynamicImage,
    rect: (u32, u32, u32, u32),
    scale: f64,
    size: [f64; 2],
    origin: [f64; 2],
) -> (RgbaImage, [f32; 4]) {
    let (x, y, width, height) = rect;
    let intrinsic = [image.width() as f64, image.height() as f64];
    let samples = PremultipliedImage(image);
    let mut strip = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 0]));
    let mut sum = [0.0_f64; 4];
    for (px, py, output) in strip.enumerate_pixels_mut() {
        // Map physical pixel centers into the CSS background rectangle.
        let local = [
            (x + px) as f64 / scale + 0.5 / scale - origin[0],
            (y + py) as f64 / scale + 0.5 / scale - origin[1],
        ];
        if local[0] < 0.0 || local[1] < 0.0 || local[0] >= size[0] || local[1] >= size[1] {
            continue;
        }
        let sx = (local[0] * intrinsic[0] / size[0] - 0.5).clamp(0.0, intrinsic[0] - 1.0);
        let sy = (local[1] * intrinsic[1] / size[1] - 0.5).clamp(0.0, intrinsic[1] - 1.0);
        let Rgba([r, g, b, alpha]) =
            image::imageops::interpolate_bilinear(&samples, sx as f32, sy as f32)
                .expect("sample is inside the decoded image");
        for (total, value) in sum.iter_mut().zip([r, g, b, alpha]) {
            *total += f64::from(value);
        }
        if alpha > 0.0 {
            *output = Rgba([
                (r / alpha).round() as u8,
                (g / alpha).round() as u8,
                (b / alpha).round() as u8,
                (alpha * 255.0).round() as u8,
            ]);
        }
    }
    for channel in &mut sum[..3] {
        *channel /= 255.0;
    }
    // Unpainted pixels contribute zero, but still occupy part of the strip.
    let count = f64::from(width) * f64::from(height);
    (strip, sum.map(|value| (value / count) as f32))
}

fn length(value: &str, reference: f64) -> Result<f64, DomainError> {
    let number = |value: &str| value.parse::<f64>().map_err(failure);
    let result = if let Some(value) = value.strip_suffix('%') {
        number(value)? * reference / 100.0
    } else if let Some(value) = value.strip_suffix("px") {
        number(value)?
    } else {
        return Err(failure(format!("unsupported CSS length: {value}")));
    };
    if !result.is_finite() {
        return Err(failure("non-finite CSS length"));
    }
    Ok(result)
}

fn background_size(value: &str, area: [f64; 2], image: [f64; 2]) -> Result<[f64; 2], DomainError> {
    if value == "cover" || value == "contain" {
        let ratios = [area[0] / image[0], area[1] / image[1]];
        let scale = if value == "cover" {
            ratios[0].max(ratios[1])
        } else {
            ratios[0].min(ratios[1])
        };
        return Ok([image[0] * scale, image[1] * scale]);
    }
    let parts: Vec<_> = value.split_whitespace().collect();
    if parts.is_empty() || parts.len() > 2 {
        return Err(failure("unsupported background-size"));
    }
    let component = |index: usize| -> Result<Option<f64>, DomainError> {
        match parts.get(index).copied().unwrap_or("auto") {
            "auto" => Ok(None),
            value => length(value, area[index]).map(Some),
        }
    };
    let size = match (component(0)?, component(1)?) {
        (None, None) => image,
        (Some(w), None) => [w, w * image[1] / image[0]],
        (None, Some(h)) => [h * image[0] / image[1], h],
        (Some(w), Some(h)) => [w, h],
    };
    if size.iter().any(|value| *value <= 0.0) {
        return Err(failure("empty background-size"));
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::future::poll_fn;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::task::Poll;
    use std::time::UNIX_EPOCH;

    use super::*;
    use tt_contracts::range::ByteRange;
    use tt_contracts::window_layout::WindowInsets;
    use tt_ports::host_resource::{
        HostResourceBody, HostResourceBodyReader, HostResourceSourceMetadata,
        HostResourceSourceRevision, OpenedHostResource,
    };

    struct MemoryBody(Vec<u8>);

    impl HostResourceBody for MemoryBody {
        fn into_reader(
            self: Box<Self>,
            range: Option<ByteRange>,
        ) -> Result<Box<dyn HostResourceBodyReader>, HostResourceStoreError> {
            let slice = match range {
                Some(range) => self.0[range.start() as usize..=range.end() as usize].to_vec(),
                None => self.0,
            };
            Ok(Box::new(MemoryReader {
                bytes: slice,
                offset: 0,
            }))
        }
    }

    struct MemoryReader {
        bytes: Vec<u8>,
        offset: usize,
    }

    impl HostResourceBodyReader for MemoryReader {
        fn read(&mut self, buffer: &mut [u8]) -> Result<usize, HostResourceStoreError> {
            let remaining = &self.bytes[self.offset..];
            let count = remaining.len().min(buffer.len());
            buffer[..count].copy_from_slice(&remaining[..count]);
            self.offset += count;
            Ok(count)
        }
    }

    struct MockAssetStore {
        assets: HashMap<PathBuf, Vec<u8>>,
        opened: Mutex<Vec<PathBuf>>,
        first_open_gate: Mutex<
            Option<(
                tokio::sync::oneshot::Sender<()>,
                std::sync::mpsc::Receiver<()>,
            )>,
        >,
    }

    impl HostResourceAssetStore for MockAssetStore {
        fn open(
            &self,
            request: HostResourceSourceRequest<'_>,
        ) -> Result<OpenedHostResource, HostResourceStoreError> {
            let HostResourceSourceRequest::UserData { relative_path, .. } = request else {
                return Err(HostResourceStoreError::not_found("unexpected request"));
            };
            self.opened
                .lock()
                .unwrap()
                .push(relative_path.to_path_buf());
            if let Some((started_tx, release_rx)) = self.first_open_gate.lock().unwrap().take() {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }
            let bytes = self
                .assets
                .get(relative_path)
                .cloned()
                .ok_or_else(|| HostResourceStoreError::not_found("missing asset"))?;
            let metadata = HostResourceSourceMetadata {
                content_type: "image/png".to_string(),
                content_length: bytes.len() as u64,
                last_modified: UNIX_EPOCH,
                revision: HostResourceSourceRevision::new(b"test"),
            };
            Ok(OpenedHostResource::new(
                metadata,
                Box::new(MemoryBody(bytes)),
            ))
        }
    }

    struct PanickingAssetStore;

    impl HostResourceAssetStore for PanickingAssetStore {
        fn open(
            &self,
            _request: HostResourceSourceRequest<'_>,
        ) -> Result<OpenedHostResource, HostResourceStoreError> {
            panic!("invalid geometry must be rejected before opening assets");
        }
    }

    fn solid_png(rgba: [u8; 4]) -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, Rgba(rgba)));
        let mut cursor = Cursor::new(Vec::new());
        image.write_to(&mut cursor, ImageFormat::Png).unwrap();
        cursor.into_inner()
    }

    fn test_window(width: u32, height: u32, scale: f64, insets: WindowInsets) -> WindowSnapshot {
        WindowSnapshot {
            revision: 1,
            width,
            height,
            scale,
            insets,
            drawer_bar: None,
        }
    }

    fn test_wallpaper(resource_path: Option<&str>) -> WindowWallpaper {
        WindowWallpaper {
            resource_path: resource_path.map(str::to_string),
            size: "cover".to_string(),
            position: "50% 50%".to_string(),
        }
    }

    #[test]
    fn strip_preserves_alpha_and_samples_pixel_centers() {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_fn(2, 1, |x, _| {
            if x == 0 {
                Rgba([80, 0, 0, 128])
            } else {
                Rgba([0, 80, 0, 255])
            }
        }));
        let (strip, average) = paint_strip(&image, (0, 0, 5, 1), 1.0, [2.0, 1.0], [1.0, 0.0]);
        assert_eq!(
            strip.into_raw(),
            [
                0, 0, 0, 0, 80, 0, 0, 128, 0, 80, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0,
            ]
        );
        let expected = [
            80.0 / 255.0 * 128.0 / 255.0,
            80.0 / 255.0,
            0.0,
            128.0 / 255.0 + 1.0,
        ];
        for (actual, total) in average.into_iter().zip(expected) {
            assert!((actual - total / 5.0).abs() < 1e-6);
        }

        let edge = DynamicImage::ImageRgba8(RgbaImage::from_fn(2, 1, |x, _| {
            if x == 0 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 255, 0, 0])
            }
        }));
        let (middle, _) = paint_strip(&edge, (1, 0, 1, 1), 1.0, [3.0, 1.0], [0.0, 0.0]);
        assert_eq!(middle.get_pixel(0, 0), &Rgba([255, 0, 0, 128]));
    }

    #[test]
    fn css_fit_preserves_aspect_ratio_and_percent_position_uses_remaining_space() {
        let area = [400.0, 800.0];
        let image = [1200.0, 600.0];
        assert_eq!(
            background_size("cover", area, image).unwrap(),
            [1600.0, 800.0]
        );
        assert_eq!(length("50%", 400.0 - 1600.0).unwrap(), -600.0);
        assert_eq!(
            background_size("contain", area, image).unwrap(),
            [400.0, 200.0]
        );
        assert_eq!(
            background_size("100% auto", area, image).unwrap(),
            [400.0, 200.0]
        );
    }

    #[tokio::test]
    async fn render_if_latest_returns_none_when_superseded_by_newer_ticket() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let store = Arc::new(MockAssetStore {
            assets: HashMap::from([
                (PathBuf::from("red.png"), solid_png([255, 0, 0, 255])),
                (PathBuf::from("green.png"), solid_png([0, 255, 0, 255])),
                (PathBuf::from("blue.png"), solid_png([0, 0, 255, 255])),
            ]),
            opened: Mutex::new(Vec::new()),
            first_open_gate: Mutex::new(Some((started_tx, release_rx))),
        });
        let renderer = Arc::new(WindowBackdropRenderer::new(store.clone()));
        let window = test_window(
            4,
            4,
            1.0,
            WindowInsets {
                top: 2,
                right: 0,
                bottom: 0,
                left: 0,
            },
        );

        let first_renderer = Arc::clone(&renderer);
        let first_window = window.clone();
        let first_task = tokio::spawn(async move {
            first_renderer
                .render_if_latest(first_window, test_wallpaper(Some("/backgrounds/red.png")))
                .await
        });

        // Wait until request 1 deterministically holds the render lock inside spawn_blocking.
        started_rx.await.unwrap();

        let mut second = std::pin::pin!(renderer.render_if_latest(
            window.clone(),
            test_wallpaper(Some("/backgrounds/green.png"))
        ));
        poll_fn(|cx| {
            assert!(second.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        let mut third = std::pin::pin!(
            renderer.render_if_latest(window, test_wallpaper(Some("/backgrounds/blue.png")))
        );
        poll_fn(|cx| {
            assert!(third.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        release_tx.send(()).unwrap();
        let (first_res, second_res, third_res) = tokio::join!(first_task, second, third);

        let first_strips = first_res
            .unwrap()
            .unwrap()
            .expect("in-flight first request must finish");
        assert_eq!(first_strips.len(), 1);
        assert!((first_strips[0].average[0] - 1.0).abs() < 1e-6);

        assert!(
            second_res.unwrap().is_none(),
            "superseded queued request must return Ok(None)"
        );

        let third_strips = third_res
            .unwrap()
            .expect("latest queued request must render");
        assert_eq!(third_strips.len(), 1);
        assert!((third_strips[0].average[2] - 1.0).abs() < 1e-6);

        assert_eq!(
            *store.opened.lock().unwrap(),
            vec![PathBuf::from("red.png"), PathBuf::from("blue.png")],
            "superseded request must never decode its wallpaper"
        );
    }

    #[tokio::test]
    async fn rejects_geometry_overflow_and_invalid_dimensions() {
        let renderer = WindowBackdropRenderer::new(Arc::new(PanickingAssetStore));
        let wallpaper = test_wallpaper(Some("/backgrounds/bg.png"));
        let zero_insets = WindowInsets::default();

        for invalid_window in [
            test_window(0, 100, 1.0, zero_insets),
            test_window(100, 0, 1.0, zero_insets),
            test_window(100, 100, 0.0, zero_insets),
            test_window(100, 100, -1.0, zero_insets),
            test_window(100, 100, f64::NAN, zero_insets),
            test_window(100, 100, f64::INFINITY, zero_insets),
            test_window(100, 100, f64::NEG_INFINITY, zero_insets),
            test_window(
                100,
                100,
                1.0,
                WindowInsets {
                    left: 60,
                    right: 41,
                    top: 0,
                    bottom: 0,
                },
            ),
            test_window(
                100,
                100,
                1.0,
                WindowInsets {
                    left: u32::MAX,
                    right: 1,
                    top: 0,
                    bottom: 0,
                },
            ),
            test_window(
                100,
                100,
                1.0,
                WindowInsets {
                    left: u32::MAX,
                    right: u32::MAX,
                    top: 0,
                    bottom: 0,
                },
            ),
            test_window(
                100,
                100,
                1.0,
                WindowInsets {
                    left: 0,
                    right: 0,
                    top: 60,
                    bottom: 41,
                },
            ),
            test_window(
                100,
                100,
                1.0,
                WindowInsets {
                    left: 0,
                    right: 0,
                    top: u32::MAX,
                    bottom: 1,
                },
            ),
            test_window(
                100,
                100,
                1.0,
                WindowInsets {
                    left: 0,
                    right: 0,
                    top: u32::MAX,
                    bottom: u32::MAX,
                },
            ),
        ] {
            let error = renderer
                .render_if_latest(invalid_window.clone(), wallpaper.clone())
                .await
                .err()
                .expect("invalid geometry must be rejected");
            assert!(
                matches!(&error, DomainError::InvalidData(message) if message.contains("invalid window geometry")),
                "window={invalid_window:?}, error={error}"
            );
        }

        // Exact inset sum equal to window dimensions is valid.
        let exact_boundary = test_window(
            100,
            100,
            1.0,
            WindowInsets {
                left: 60,
                right: 40,
                top: 70,
                bottom: 30,
            },
        );
        assert!(
            renderer
                .render_if_latest(exact_boundary, test_wallpaper(None))
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );

        // Non-finite or non-positive CSS dimensions are also rejected.
        for bad_size in ["0px 100px", "-10px 100px", "NaNpx 100px", "10px 20px 30px"] {
            assert!(
                matches!(
                    background_size(bad_size, [400.0, 400.0], [100.0, 100.0]),
                    Err(DomainError::InvalidData(_))
                ),
                "bad_size={bad_size}"
            );
        }
        for bad_len in ["NaNpx", "infpx", "inf%", "10em"] {
            assert!(
                matches!(length(bad_len, 100.0), Err(DomainError::InvalidData(_))),
                "bad_len={bad_len}"
            );
        }
    }
}
