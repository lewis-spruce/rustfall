//! Image helpers: downscale, JPEG encode and change gating.

use std::io::Cursor;

use image::imageops::FilterType;
use image::{GrayImage, ImageBuffer, Luma, RgbImage};

use crate::error::{Error, Result};

pub const THUMB: (u32, u32) = (96, 60);

/// Size with the long edge capped at max_edge, aspect kept, never upscaled.
pub fn fit_size(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let long_edge = width.max(height);
    if long_edge <= max_edge {
        return (width, height);
    }
    let s = max_edge as f64 / long_edge as f64;
    (
        (crate::pyfmt::py_round_int(width as f64 * s) as u32).max(1),
        (crate::pyfmt::py_round_int(height as f64 * s) as u32).max(1),
    )
}

pub fn downscale(img: &RgbImage, max_edge: u32) -> RgbImage {
    let (w, h) = fit_size(img.width(), img.height(), max_edge);
    if (w, h) == img.dimensions() {
        return img.clone();
    }
    image::imageops::resize(img, w, h, FilterType::Triangle)
}

pub fn encode_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(1, 100));
    img.write_with_encoder(enc).map_err(|e| Error::new("OSError", format!("cannot encode JPEG: {e}")))?;
    Ok(buf.into_inner())
}

pub fn decode_jpeg(jpeg: &[u8]) -> Result<RgbImage> {
    image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .map(|i| i.to_rgb8())
        .map_err(|e| Error::new("UnidentifiedImageError", format!("cannot identify image file: {e}")))
}

/// ITU-R 601-2 luma, as Pillow's `convert("L")` computes it.
pub fn to_gray(img: &RgbImage) -> GrayImage {
    ImageBuffer::from_fn(img.width(), img.height(), |x, y| {
        let p = img.get_pixel(x, y).0;
        let l = (p[0] as u32 * 19595 + p[1] as u32 * 38470 + p[2] as u32 * 7471 + 0x8000) >> 16;
        Luma([l as u8])
    })
}

pub fn thumbnail(img: &RgbImage) -> GrayImage {
    image::imageops::resize(&to_gray(img), THUMB.0, THUMB.1, FilterType::Triangle)
}

/// Mean absolute difference of two gray thumbnails, 0..255. None -> 255.
pub fn diff_score(a: Option<&GrayImage>, b: &GrayImage) -> f64 {
    let Some(a) = a else { return 255.0 };
    if a.dimensions() != b.dimensions() {
        return 255.0;
    }
    let total: u64 = a.pixels().zip(b.pixels()).map(|(p, q)| (p.0[0] as i32 - q.0[0] as i32).unsigned_abs() as u64).sum();
    total as f64 / (a.width() as f64 * a.height() as f64).max(1.0)
}

/// Keep a frame when it differs enough from the last kept frame, or when
/// `heartbeat_s` has passed so the model never works from a stale view.
pub struct ChangeGate {
    pub threshold: f64,
    pub heartbeat_s: f64,
    pub last_thumb: Option<GrayImage>,
    pub last_kept_t: Option<f64>,
}

impl Default for ChangeGate {
    fn default() -> Self {
        Self::new(1.5, 2.0)
    }
}

impl ChangeGate {
    pub fn new(threshold: f64, heartbeat_s: f64) -> Self {
        ChangeGate { threshold, heartbeat_s, last_thumb: None, last_kept_t: None }
    }

    /// (keep, changed, score)
    pub fn check(&mut self, img: &RgbImage, t: f64) -> (bool, bool, f64) {
        let th = thumbnail(img);
        let score = diff_score(self.last_thumb.as_ref(), &th);
        let changed = score >= self.threshold;
        let heartbeat = self.last_kept_t.is_none_or(|k| t - k >= self.heartbeat_s);
        let keep = changed || heartbeat;
        if keep {
            self.last_thumb = Some(th);
            self.last_kept_t = Some(t);
        }
        (keep, changed, score)
    }
}
