//! Screen grab backends. Each returns an RGB image already at the target size.
//!
//! - ScreenCaptureKit (macOS 14+): SCScreenshotManager with an
//!   SCContentFilter that can exclude apps by bundle id. The GPU scales.
//! - The portable `mss` fallback of the Python brain is not part of this
//!   build; asking for it is an error.

use image::RgbImage;

use crate::error::{Error, Result};
use crate::types::DisplayGeometry;

pub trait CaptureBackend: Send {
    fn name(&self) -> &str;
    fn grab(&mut self, display: &DisplayGeometry, max_edge: u32) -> Result<RgbImage>;
}

fn capture_error(msg: impl Into<String>) -> Error {
    Error::new("CaptureError", msg)
}

#[cfg(target_os = "macos")]
pub struct SckCapture(pub crate::act::macos::sck::SckBackend);

#[cfg(target_os = "macos")]
impl CaptureBackend for SckCapture {
    fn name(&self) -> &str {
        "screencapturekit"
    }
    fn grab(&mut self, display: &DisplayGeometry, max_edge: u32) -> Result<RgbImage> {
        let (w, h) = super::gate::fit_size(
            (display.width_pt * display.scale) as u32,
            (display.height_pt * display.scale) as u32,
            max_edge,
        );
        self.0.grab(display, w, h)
    }
}

pub fn make_backend(prefer: &str, exclude_bundle_ids: &[String]) -> Result<Box<dyn CaptureBackend>> {
    let mut errors: Vec<String> = Vec::new();
    if cfg!(windows) {
        if !exclude_bundle_ids.is_empty() {
            return Err(capture_error("--exclude-app requires macOS. Windows captures the entire selected display."));
        }
        if prefer == "sck" || prefer == "screencapturekit" {
            return Err(capture_error("sck is macOS-only; use --capture-backend mss on Windows"));
        }
    }
    if matches!(prefer, "auto" | "sck" | "screencapturekit") {
        #[cfg(target_os = "macos")]
        match crate::act::macos::sck::SckBackend::new(exclude_bundle_ids.to_vec(), true) {
            Ok(b) => return Ok(Box::new(SckCapture(b))),
            Err(e) => errors.push(format!("sck: {}", e.message)),
        }
        #[cfg(not(target_os = "macos"))]
        errors.push("sck: ScreenCaptureKit needs macOS".into());
    }
    if matches!(prefer, "auto" | "mss") {
        errors.push("mss: not available in this build".into());
    }
    if errors.is_empty() {
        return Err(capture_error(format!("unknown capture backend {prefer}")));
    }
    Err(capture_error(errors.join("; ")))
}

/// A backend that returns a fixed image (tests, offline benches).
pub struct StaticCapture {
    pub image: RgbImage,
}

impl CaptureBackend for StaticCapture {
    fn name(&self) -> &str {
        "static"
    }
    fn grab(&mut self, _display: &DisplayGeometry, max_edge: u32) -> Result<RgbImage> {
        Ok(super::gate::downscale(&self.image, max_edge))
    }
}
