//! Images made fit for a model (src/core/media/normalize.ts): `cropImageBytes`
//! and `normalizeImageBytes`. A model-ready copy is a PNG or JPEG no larger
//! than 2048 px on its long edge and about 300 KB, cached by the source's
//! SHA-256 next to the originals; the original is never changed.
//!
//! Node re-encodes with sharp (libvips), this module with the `image` crate:
//! the decisions (refusals, PNG or JPEG, size, cache name) are the same, the
//! encoded bytes are not. BMP, HEIC and AVIF are sniffed but not decoded
//! here; sharp's prebuilt libvips does not read BMP either, but reads AVIF
//! (a recorded deviation).

use std::io::Cursor;
use std::path::Path;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::images::{MAX_SOURCE_IMAGE_BYTES, sniff_image_type};

pub const MAX_IMAGE_EDGE: u32 = 2048;
pub const TARGET_IMAGE_BYTES: usize = 300 * 1024;
/// Where model-ready copies live, relative to a workspace root.
pub const MEDIA_CACHE_DIR: &str = ".octipus/media/cache";
const MAX_INPUT_PIXELS: u64 = 100_000_000;
/// The memory a decoder gets for a small picture too.
const MIN_WORK_BYTES: u64 = 64 << 20;
/// `MediaError` for bytes that are no image this install reads.
pub const NOT_READABLE: &str =
    "Not an image this install can read (PNG, JPEG, GIF, WebP, BMP, TIFF, HEIC or AVIF).";

/// What cropping or normalizing throws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaError {
    /// Node's `MediaError`: a refusal with its reason.
    Refused(String),
    /// A decoder or encoder failure (sharp's own errors in Node).
    Failed(String),
}

/// A model-ready copy (`MediaRef` of kind `image`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRef {
    /// Absolute path of the copy.
    pub path: String,
    pub mime_type: &'static str,
    /// SHA-256 (hex) of the source bytes.
    pub sha256: String,
}

impl MediaRef {
    /// `{ kind, path, mimeType, sha256, source }` as Node serialises it.
    #[must_use]
    pub fn to_json(&self, source: &str) -> Value {
        json!({ "kind": "image", "path": self.path, "mimeType": self.mime_type, "sha256": self.sha256, "source": source })
    }
}

/// A region in pixels of the original image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// `Math.round`: halves go up (towards +∞).
fn js_round(v: f64) -> f64 {
    (v + 0.5).floor()
}

fn failed(e: image::ImageError) -> MediaError {
    match e {
        image::ImageError::Unsupported(_) => {
            MediaError::Failed("Input buffer contains unsupported image format".into())
        }
        other => MediaError::Failed(other.to_string()),
    }
}

/// The decoder of a picture of an accepted size, held to the memory that size
/// needs.
pub(crate) fn decoder(bytes: &[u8]) -> Result<impl ImageDecoder + '_, MediaError> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| MediaError::Failed(e.to_string()))?;
    let mut limits = Limits::default();
    // For what comes before the size is known, such as a packed colour profile:
    // a larger one is left out.
    limits.max_alloc = Some(MIN_WORK_BYTES);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(failed)?;
    let (w, h) = decoder.dimensions();
    let pixels = u64::from(w) * u64::from(h);
    if pixels > MAX_INPUT_PIXELS {
        return Err(MediaError::Failed("Input image exceeds pixel limit".into()));
    }
    // What a decoder may need besides the picture itself. The frame of a GIF
    // names a size of its own: 40 bytes asked for 17 GB.
    limits.max_alloc = Some((decoder.total_bytes() * 2).max(MIN_WORK_BYTES));
    decoder.set_limits(limits).map_err(failed)?;
    Ok(decoder)
}

/// Decode the first frame, EXIF rotation applied; also whether it has alpha
/// and its stored pixel count (sharp's `metadata()` before rotation).
fn decode(bytes: &[u8]) -> Result<(DynamicImage, bool, u64), MediaError> {
    let mut decoder = decoder(bytes)?;
    let (w, h) = decoder.dimensions();
    let pixels = u64::from(w) * u64::from(h);
    let has_alpha = decoder.color_type().has_alpha();
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder).map_err(failed)?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    Ok((img, has_alpha, pixels))
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, MediaError> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .map_err(|e| MediaError::Failed(e.to_string()))?;
    Ok(out.into_inner())
}

/// JPEG at `quality`, transparent pixels flattened onto white.
fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, MediaError> {
    let rgba = img.to_rgba8();
    let flat = RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [red, green, blue, alpha] = rgba.get_pixel(x, y).0;
        let over = |channel: u8| {
            let alpha = u32::from(alpha);
            let mixed = (u32::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255;
            u8::try_from(mixed).unwrap_or(u8::MAX)
        };
        image::Rgb([over(red), over(green), over(blue)])
    });
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(&flat)
        .map_err(|e| MediaError::Failed(e.to_string()))?;
    Ok(out)
}

/// Fit inside `edge`×`edge`, never enlarged.
fn fit(img: &DynamicImage, edge: u32) -> DynamicImage {
    if img.width() <= edge && img.height() <= edge {
        img.clone()
    } else {
        img.resize(edge, edge, image::imageops::FilterType::Lanczos3)
    }
}

/// `cropImageBytes`: a crop of `bytes` in original pixels (EXIF rotation
/// applied first), PNG. A region outside the image is refused with its size.
///
/// # Errors
/// [`MediaError::Refused`] for no image or a region outside it; [`MediaError::Failed`] when decoding fails.
pub fn crop_image_bytes(bytes: &[u8], region: ImageRegion) -> Result<Vec<u8>, MediaError> {
    if sniff_image_type(bytes).is_none() {
        return Err(MediaError::Refused(NOT_READABLE.into()));
    }
    let (img, _, _) = decode(bytes)?;
    let (width, height) = (f64::from(img.width()), f64::from(img.height()));
    let (left, top, w, h) = (
        js_round(region.x),
        js_round(region.y),
        js_round(region.width),
        js_round(region.height),
    );
    if left < 0.0 || top < 0.0 || w < 1.0 || h < 1.0 || left + w > width || top + h > height {
        return Err(MediaError::Refused(format!(
            "The region is outside the image, which is {}×{} pixels.",
            img.width(),
            img.height()
        )));
    }
    // In range: every value is a whole number within the image's u32 size.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cropped = img.crop_imm(left as u32, top as u32, w as u32, h as u32);
    encode_png(&cropped)
}

fn too_big(len: u64) -> MediaError {
    let mb = 1024.0 * 1024.0;
    #[allow(clippy::cast_precision_loss)]
    let size = js_round(len as f64 / mb);
    MediaError::Refused(format!(
        "Image is {size} MB; the limit is {} MB.",
        MAX_SOURCE_IMAGE_BYTES / 1024 / 1024
    ))
}

/// `normalizeImageBytes`: the model-ready copy of `bytes` in `cache_dir`
/// (`<sha256>.png|jpg`), reused when it is already there.
///
/// # Errors
/// [`MediaError::Refused`] for a source that is too large or no image;
/// [`MediaError::Failed`] for decoder, encoder and file errors.
pub fn normalize_image_bytes(bytes: &[u8], cache_dir: &str) -> Result<MediaRef, MediaError> {
    if bytes.len() as u64 > MAX_SOURCE_IMAGE_BYTES {
        return Err(too_big(bytes.len() as u64));
    }
    let Some(source_type) = sniff_image_type(bytes) else {
        return Err(MediaError::Refused(NOT_READABLE.into()));
    };
    let sha256 = sha256_hex(bytes);
    for (ext, mime_type) in [("png", "image/png"), ("jpg", "image/jpeg")] {
        let path = Path::new(cache_dir).join(format!("{sha256}.{ext}"));
        if path.exists() {
            // A copy in use stays: the daily prune removes those unused for 30 days.
            let now = std::time::SystemTime::now();
            let _ = std::fs::File::options()
                .write(true)
                .open(&path)
                .and_then(|f| {
                    f.set_times(
                        std::fs::FileTimes::new()
                            .set_accessed(now)
                            .set_modified(now),
                    )
                });
            return Ok(MediaRef {
                path: path.to_string_lossy().into_owned(),
                mime_type,
                sha256,
            });
        }
    }
    let (img, has_alpha, pixels) = decode(bytes)?;
    // Keep PNG for graphics with transparency or few colours (screenshots, text); JPEG for photos.
    let keep_png = source_type == "image/png" && (has_alpha || pixels < 1_500_000);
    let first = fit(&img, MAX_IMAGE_EDGE);
    let (mut out, mut mime_type) = if keep_png {
        (encode_png(&first)?, "image/png")
    } else {
        (encode_jpeg(&first, 85)?, "image/jpeg")
    };
    // Still too heavy: JPEG at falling quality, then a smaller edge.
    for (quality, edge) in [(75, MAX_IMAGE_EDGE), (65, 1536), (60, 1024)] {
        if out.len() <= TARGET_IMAGE_BYTES {
            break;
        }
        out = encode_jpeg(&fit(&img, edge), quality)?;
        mime_type = "image/jpeg";
    }
    let ext = if mime_type == "image/png" {
        "png"
    } else {
        "jpg"
    };
    // The folder the cache is in may be a project with its own repository.
    // Any other `cache_dir`, as one reached by a link, is not the app's alone.
    if Path::new(cache_dir).ends_with(MEDIA_CACHE_DIR) {
        keep_out_of_git(Path::new(cache_dir)).map_err(|e| MediaError::Failed(e.to_string()))?;
    }
    let path = Path::new(cache_dir).join(format!("{sha256}.{ext}"));
    write_private(&path, &out).map_err(|e| MediaError::Failed(e.to_string()))?;
    Ok(MediaRef {
        path: path.to_string_lossy().into_owned(),
        mime_type,
        sha256,
    })
}

/// Makes the app's own folder `dir`, with a `.gitignore` that hides all of it
/// from a repository around it. One that exists stays as it is.
///
/// # Errors
/// The folder or the file cannot be written.
pub fn keep_out_of_git(dir: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    std::fs::create_dir_all(dir)?;
    // `create_new` does not follow a link.
    let new = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(dir.join(".gitignore"));
    match new {
        Ok(mut file) => file.write_all(b"*\n"),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// `writeFile(path, data, { mode: 0o600 })` after `mkdir -p` of its directory.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, alpha: bool) -> Vec<u8> {
        let img = if alpha {
            DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
                w,
                h,
                image::Rgba([200, 0, 0, 128]),
            ))
        } else {
            DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, image::Rgb([200, 0, 0])))
        };
        encode_png(&img).unwrap()
    }

    #[test]
    fn crops_in_original_pixels_with_js_rounding() {
        let src = png(40, 20, false);
        let r = |x, y, width, height| ImageRegion {
            x,
            y,
            width,
            height,
        };
        let out = crop_image_bytes(&src, r(-0.4, 0.0, 10.5, 20.0)).unwrap();
        assert_eq!(crate::images::image_dimensions(&out), Some((11, 20)));
        assert_eq!(
            crop_image_bytes(&src, r(30.0, 0.0, 11.0, 1.0)),
            Err(MediaError::Refused(
                "The region is outside the image, which is 40×20 pixels.".into()
            ))
        );
        assert!(matches!(
            crop_image_bytes(b"plain", r(0.0, 0.0, 1.0, 1.0)),
            Err(MediaError::Refused(m)) if m == NOT_READABLE
        ));
    }

    #[test]
    fn normalizes_once_into_the_cache_by_source_hash() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("c").to_string_lossy().into_owned();
        let src = png(40, 20, true);
        let a = normalize_image_bytes(&src, &cache).unwrap();
        assert_eq!(a.mime_type, "image/png");
        assert!(a.path.ends_with(&format!("{}.png", sha256_hex(&src))));
        assert_eq!(normalize_image_bytes(&src, &cache).unwrap(), a);
        assert_eq!(
            std::fs::metadata(&a.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // A photo-sized PNG without alpha becomes a JPEG.
        let photo = normalize_image_bytes(&png(1300, 1200, false), &cache).unwrap();
        assert_eq!(photo.mime_type, "image/jpeg");
        assert_eq!(
            normalize_image_bytes(&vec![0u8; 25 * 1024 * 1024 + 1], &cache),
            Err(MediaError::Refused(
                "Image is 25 MB; the limit is 25 MB.".into()
            ))
        );
    }

    #[test]
    fn large_images_fit_the_long_edge() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().to_string_lossy().into_owned();
        let out = normalize_image_bytes(&png(3000, 100, true), &cache).unwrap();
        let bytes = std::fs::read(out.path).unwrap();
        assert_eq!(crate::images::image_dimensions(&bytes), Some((2048, 68)));
    }

    #[test]
    fn crop_edges_accept_exact_fit_and_refuse_rounded_empty_or_overflow() {
        let src = png(40, 20, false);
        for (x, y, width, height, expected) in [
            (0.0, 0.0, 40.0, 20.0, (40, 20)),
            (39.0, 19.0, 1.0, 1.0, (1, 1)),
            (-0.5, -0.5, 0.5, 0.5, (1, 1)),
        ] {
            let bytes = crop_image_bytes(
                &src,
                ImageRegion {
                    x,
                    y,
                    width,
                    height,
                },
            )
            .unwrap();
            assert_eq!(crate::images::image_dimensions(&bytes), Some(expected));
        }
        for (x, y, width, height) in [
            (-0.5001, 0.0, 1.0, 1.0),
            (0.0, -0.5001, 1.0, 1.0),
            (0.0, 0.0, 0.4999, 1.0),
            (0.0, 0.0, 1.0, 0.4999),
            (39.5, 0.0, 1.0, 1.0),
            (0.0, 19.5, 1.0, 1.0),
        ] {
            assert_eq!(
                crop_image_bytes(
                    &src,
                    ImageRegion {
                        x,
                        y,
                        width,
                        height
                    }
                ),
                Err(MediaError::Refused(
                    "The region is outside the image, which is 40×20 pixels.".into()
                )),
                "region: {x}, {y}, {width}, {height}"
            );
        }
    }

    #[test]
    fn source_size_limit_is_inclusive_and_refusal_creates_no_cache() {
        let dir = tempfile::tempdir().unwrap();
        let accepted = dir.path().join("accepted").to_string_lossy().into_owned();
        let refused = dir.path().join("refused").to_string_lossy().into_owned();
        let mut src = png(40, 20, false);
        src.resize(usize::try_from(MAX_SOURCE_IMAGE_BYTES).unwrap(), 0);
        let out = normalize_image_bytes(&src, &accepted).unwrap();
        assert_eq!(
            crate::images::image_dimensions(&std::fs::read(out.path).unwrap()),
            Some((40, 20))
        );
        src.push(0);
        assert_eq!(
            normalize_image_bytes(&src, &refused),
            Err(MediaError::Refused(
                "Image is 25 MB; the limit is 25 MB.".into()
            ))
        );
        assert!(!Path::new(&refused).exists());
    }

    #[test]
    fn benchmark_cached_normalization_without_timing_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().to_string_lossy().into_owned();
        let src = png(40, 20, true);
        let expected = normalize_image_bytes(&src, &cache).unwrap();
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            assert_eq!(normalize_image_bytes(&src, &cache).unwrap(), expected);
        }
        eprintln!(
            "1000 cached image normalizations: {:?} (observational)",
            start.elapsed()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
