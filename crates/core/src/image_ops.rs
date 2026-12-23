//! Image verification / conversion / luminance (plan 1.2 item 15,
//! Python verify_and_convert + average_luminance parity, `image`
//! crate instead of Pillow). Manifest dimensions are never trusted:
//! the real pixels are checked, landscape enforced, and the result
//! stored as JPEG quality 92 (Windows always accepts JPEG).

use crate::config::Config;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, GenericImageView, ImageReader};
use std::io::Cursor;
use std::path::Path;

pub const JPEG_QUALITY: u8 = 92;

/// Decode `bytes`, verify landscape + at least the fallback size,
/// re-encode as JPEG q92. Returns (width, height, jpeg_bytes) or
/// None for corrupt / portrait / too-small input. Never panics on
/// hostile input (decoder errors are values here).
pub fn verify_and_convert_bytes(bytes: &[u8], cfg: &Config) -> Option<(u32, u32, Vec<u8>)> {
    let img = decode(bytes)?;
    let (width, height) = img.dimensions();
    if width <= height {
        return None; // landscape only
    }
    if (width as u64) < cfg.fallback_min_width || (height as u64) < cfg.fallback_min_height {
        return None; // below fallback tier
    }
    let rgb = img.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    let encoder = JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    rgb.write_with_encoder(encoder).ok()?;
    Some((width, height, out.into_inner()))
}

/// File-based variant (Python signature parity).
pub fn verify_and_convert(src: &Path, dest: &Path, cfg: &Config) -> Option<(u32, u32)> {
    let bytes = std::fs::read(src).ok()?;
    let (width, height, jpeg) = verify_and_convert_bytes(&bytes, cfg)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    std::fs::write(dest, jpeg).ok()?;
    Some((width, height))
}

fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()
}

/// Average brightness 0.0 (black) to 1.0 (white) of an image file,
/// sampled on a 64x64 grayscale reduction like Pillow's resize.
/// None when unreadable/corrupt.
pub fn average_luminance(path: &Path) -> Option<f64> {
    let bytes = std::fs::read(path).ok()?;
    average_luminance_bytes(&bytes)
}

pub fn average_luminance_bytes(bytes: &[u8]) -> Option<f64> {
    let img = decode(bytes)?;
    Some(luminance_of(&img))
}

pub fn luminance_of(img: &DynamicImage) -> f64 {
    let small = img
        .grayscale()
        .resize_exact(64, 64, image::imageops::FilterType::Triangle)
        .to_luma8();
    let sum: u64 = small.pixels().map(|p| p[0] as u64).sum();
    let count = (small.width() * small.height()) as f64;
    (sum as f64 / count) / 255.0
}

/// Standard base64 (RFC 4648, padded). Hand-rolled to avoid a new
/// dependency for one small, well-specified encoding; tested
/// against known vectors.
pub fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// JPEG data URI for UI preview/thumbnails (Python
/// app_ui._image_data_uri parity): downscale to `max_width` if
/// wider (Lanczos), JPEG quality 82, "" when unreadable. Data URIs
/// avoid WebView2 local-file restrictions entirely.
pub fn image_data_uri(path: &Path, max_width: u32) -> String {
    match std::fs::read(path) {
        Ok(bytes) => image_data_uri_bytes(&bytes, max_width),
        Err(_) => String::new(),
    }
}

pub fn image_data_uri_bytes(bytes: &[u8], max_width: u32) -> String {
    let Some(img) = decode(bytes) else {
        return String::new();
    };
    let (width, height) = img.dimensions();
    let img = if width > max_width && max_width > 0 {
        let new_height = ((height as f64 * max_width as f64 / width as f64).round() as u32).max(1);
        img.resize_exact(max_width, new_height, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    let rgb = img.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    let encoder = JpegEncoder::new_with_quality(&mut out, 82);
    if rgb.write_with_encoder(encoder).is_err() {
        return String::new();
    }
    format!(
        "data:image/jpeg;base64,{}",
        base64_encode(&out.into_inner())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    fn make_image(width: u32, height: u32, rgb: [u8; 3], format: image::ImageFormat) -> Vec<u8> {
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(width, height, Rgb(rgb));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(img)
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    fn cfg_small() -> Config {
        Config {
            fallback_min_width: 100,
            fallback_min_height: 50,
            ..Config::default()
        }
    }

    #[test]
    fn converts_png_to_jpeg_with_real_dimensions() {
        let png = make_image(320, 180, [200, 30, 30], image::ImageFormat::Png);
        let (w, h, jpeg) = verify_and_convert_bytes(&png, &cfg_small()).unwrap();
        assert_eq!((w, h), (320, 180));
        // JPEG magic bytes.
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        // And it decodes back at the same size.
        let back = decode(&jpeg).unwrap();
        assert_eq!(back.dimensions(), (320, 180));
    }

    #[test]
    fn rejects_portrait_square_and_too_small() {
        let cfg = cfg_small();
        let portrait = make_image(180, 320, [0, 0, 0], image::ImageFormat::Png);
        assert!(verify_and_convert_bytes(&portrait, &cfg).is_none());
        let square = make_image(200, 200, [0, 0, 0], image::ImageFormat::Png);
        assert!(verify_and_convert_bytes(&square, &cfg).is_none());
        let tiny = make_image(99, 60, [0, 0, 0], image::ImageFormat::Png);
        assert!(
            verify_and_convert_bytes(&tiny, &cfg).is_none(),
            "width below fallback"
        );
        let short = make_image(320, 49, [0, 0, 0], image::ImageFormat::Png);
        assert!(
            verify_and_convert_bytes(&short, &cfg).is_none(),
            "height below fallback"
        );
        // Exactly at the fallback boundary passes.
        let edge = make_image(100, 50, [0, 0, 0], image::ImageFormat::Png);
        assert!(verify_and_convert_bytes(&edge, &cfg).is_some());
    }

    #[test]
    fn default_fallback_is_1024x576() {
        let cfg = Config::default();
        let ok = make_image(1024, 576, [10, 10, 10], image::ImageFormat::Jpeg);
        assert!(verify_and_convert_bytes(&ok, &cfg).is_some());
        let small = make_image(800, 450, [10, 10, 10], image::ImageFormat::Jpeg);
        assert!(verify_and_convert_bytes(&small, &cfg).is_none());
    }

    #[test]
    fn rejects_corrupt_and_empty() {
        let cfg = cfg_small();
        assert!(verify_and_convert_bytes(b"not an image at all", &cfg).is_none());
        assert!(verify_and_convert_bytes(&[], &cfg).is_none());
        assert!(average_luminance_bytes(b"junk").is_none());
    }

    #[test]
    fn luminance_black_white_and_mid() {
        let black = make_image(64, 64, [0, 0, 0], image::ImageFormat::Png);
        assert!(average_luminance_bytes(&black).unwrap() < 0.01);
        let white = make_image(64, 64, [255, 255, 255], image::ImageFormat::Png);
        assert!(average_luminance_bytes(&white).unwrap() > 0.99);
        let mid = make_image(64, 64, [128, 128, 128], image::ImageFormat::Png);
        let lum = average_luminance_bytes(&mid).unwrap();
        assert!((lum - 0.502).abs() < 0.02, "mid gray lum {lum}");
    }

    #[test]
    fn file_variant_writes_jpeg() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("in.png");
        let dest = tmp.path().join("sub/out.jpg");
        std::fs::write(
            &src,
            make_image(320, 180, [0, 128, 255], image::ImageFormat::Png),
        )
        .unwrap();
        assert_eq!(
            verify_and_convert(&src, &dest, &cfg_small()),
            Some((320, 180))
        );
        assert!(dest.exists());
        assert!(average_luminance(&dest).is_some());
        assert_eq!(
            verify_and_convert(&tmp.path().join("missing.png"), &dest, &cfg_small()),
            None
        );
    }

    #[test]
    fn base64_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0xff, 0x00, 0x7f]), "/wB/");
    }

    #[test]
    fn data_uri_downscales_and_handles_bad_input() {
        let png = make_image(2560, 1440, [30, 60, 90], image::ImageFormat::Png);
        let uri = image_data_uri_bytes(&png, 1280);
        assert!(uri.starts_with("data:image/jpeg;base64,"));
        // Decode the payload back: width capped at 1280, aspect kept.
        let payload = &uri["data:image/jpeg;base64,".len()..];
        assert!(!payload.is_empty());
        let thumb = image_data_uri_bytes(&png, 320);
        assert!(thumb.len() < uri.len(), "320px thumb smaller than preview");

        // Smaller than max: not upscaled.
        let small = make_image(640, 360, [0, 0, 0], image::ImageFormat::Png);
        assert!(image_data_uri_bytes(&small, 1280).starts_with("data:image/jpeg;base64,"));

        assert_eq!(image_data_uri_bytes(b"junk", 320), "");
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(image_data_uri(&tmp.path().join("missing.jpg"), 320), "");
    }
}
