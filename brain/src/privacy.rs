//! Frame privacy guard for tests and benchmarks against one target app.
//!
//! In Private mode the client must send only the target app's windows,
//! everything else black. `lit_outside` measures how much of a frame is lit
//! outside a box around the app, so a run can refuse to continue when
//! capture is not limited to the target. A heuristic on one observed frame,
//! not proof; the enforcement is the client's per-frame window mask.

use std::collections::HashMap;
use std::time::Instant;

use image::GrayImage;

use crate::capture::gate::{decode_jpeg, to_gray};
use crate::error::{Error, Result};
use crate::pyfmt::py_round;

/// gray level above which a pixel counts as content
pub const LIT: u8 = 24;
pub const MAX_LIT_OUTSIDE: f64 = 0.02;

fn gray(jpeg: &[u8]) -> Result<GrayImage> {
    Ok(to_gray(&decode_jpeg(jpeg)?))
}

/// Share of lit pixels outside `box` (x0, y0, x1, y1, inclusive) in frame pixels.
pub fn lit_outside(jpeg: &[u8], bx: (i64, i64, i64, i64)) -> Result<f64> {
    let g = gray(jpeg)?;
    let (x0, y0, x1, y1) = bx;
    let (w, h) = (g.width() as i64, g.height() as i64);
    let mut lit = 0u64;
    for (x, y, p) in g.enumerate_pixels() {
        let (x, y) = (x as i64, y as i64);
        let inside = x0 <= x && x <= x1 && y0 <= y && y <= y1;
        if !inside && p.0[0] > LIT {
            lit += 1;
        }
    }
    let inside = 0.max(x1.min(w - 1) - x0.max(0) + 1) * 0.max(y1.min(h - 1) - y0.max(0) + 1);
    Ok(lit as f64 / 1.max(w * h - inside) as f64)
}

/// Box around element rects (x, y, w, h) plus margins for window chrome.
pub fn box_around(points: &[(i64, i64, i64, i64)], margin_x: i64, margin_y: i64) -> (i64, i64, i64, i64) {
    (
        points.iter().map(|p| p.0).min().unwrap_or(0) - margin_x,
        points.iter().map(|p| p.1).min().unwrap_or(0) - margin_y,
        points.iter().map(|p| p.0 + p.2).max().unwrap_or(0) + margin_x,
        points.iter().map(|p| p.1 + p.3).max().unwrap_or(0) + margin_y,
    )
}

/// Share of lit pixels outside the union of window rects [x, y, w, h], each
/// grown by `pad` px for JPEG bleed at the mask edge.
pub fn lit_outside_rects(jpeg: &[u8], rects: &[[i64; 4]], pad: i64) -> Result<f64> {
    Ok(lit_outside_rects_gray(&gray(jpeg)?, rects, pad))
}

fn lit_outside_rects_gray(g: &GrayImage, rects: &[[i64; 4]], pad: i64) -> f64 {
    let (mut outside, mut lit) = (0u64, 0u64);
    for (x, y, p) in g.enumerate_pixels() {
        let (x, y) = (x as i64, y as i64);
        let kept =
            rects.iter().any(|&[rx, ry, rw, rh]| rx - pad <= x && x <= rx + rw + pad && ry - pad <= y && y <= ry + rh + pad);
        if !kept {
            outside += 1;
            if p.0[0] > LIT {
                lit += 1;
            }
        }
    }
    lit as f64 / outside.max(1) as f64
}

fn valid_rects(rects: &[[i64; 4]]) -> Vec<[i64; 4]> {
    rects.iter().filter(|r| r[2] > 0 && r[3] > 0).copied().collect()
}

/// Per-frame check: a frame passes only when nothing is lit outside the
/// target's window rects (kept per frame size). A frame of a size not
/// learned yet is held back; held frames for over `max_held_s` in a row trip
/// the guard. A frame that fails against known rects trips the guard: it and
/// every later frame are refused. Fails closed: no rects means nothing passes.
pub struct FrameGuard {
    pub by_size: HashMap<(u32, u32), Vec<[i64; 4]>>,
    pub unknown: Option<(u32, u32)>,
    /// rects valid for every size (tests)
    pub any_size: Vec<[i64; 4]>,
    pub limit: f64,
    pub passed: u64,
    pub blocked: u64,
    pub held: u64,
    pub held_since: Option<f64>,
    pub max_held_s: f64,
    pub tripped: Option<String>,
    pub worst: f64,
    /// (w, h, lit outside, passed), first 64 frames
    pub log: Vec<(u32, u32, f64, bool)>,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
}

impl FrameGuard {
    pub fn new(rects: &[[i64; 4]], size: Option<(u32, u32)>, limit: f64) -> Self {
        let t0 = Instant::now();
        let mut g = FrameGuard {
            by_size: HashMap::new(),
            unknown: None,
            any_size: if size.is_none() { valid_rects(rects) } else { vec![] },
            limit,
            passed: 0,
            blocked: 0,
            held: 0,
            held_since: None,
            max_held_s: 2.0,
            tripped: None,
            worst: 0.0,
            log: vec![],
            clock: Box::new(move || t0.elapsed().as_secs_f64()),
        };
        if let Some(s) = size {
            g.learn(s, rects);
        }
        g
    }

    /// Replace the monotonic clock (tests).
    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    /// Trip if the current run of held frames is older than the limit.
    pub fn held_too_long(&mut self) -> bool {
        if let (None, Some(since)) = (&self.tripped, self.held_since) {
            if (self.clock)() - since > self.max_held_s {
                self.tripped = Some(format!("frames held (unknown size) for over {} s", crate::pyfmt::py_g(self.max_held_s)));
            }
        }
        self.tripped.is_some()
    }

    pub fn learn(&mut self, size: (u32, u32), rects: &[[i64; 4]]) {
        let r = valid_rects(rects);
        if !r.is_empty() {
            self.by_size.insert(size, r);
            if self.unknown == Some(size) {
                self.unknown = None;
            }
        }
    }

    pub fn check(&mut self, jpeg: &[u8]) -> bool {
        if self.tripped.is_some() {
            self.blocked += 1;
            return false;
        }
        let Ok(g) = gray(jpeg) else {
            self.blocked += 1;
            return false;
        };
        self.check_gray(&g)
    }

    /// `check` for a frame already decoded (the session decodes each frame
    /// once, off the socket loop).
    pub fn check_gray(&mut self, g: &GrayImage) -> bool {
        if self.tripped.is_some() {
            self.blocked += 1;
            return false;
        }
        let size = (g.width(), g.height());
        let rects = self.by_size.get(&size).cloned().unwrap_or_else(|| self.any_size.clone());
        let frac = if rects.is_empty() { 1.0 } else { lit_outside_rects_gray(g, &rects, 6) };
        let ok = !rects.is_empty() && frac <= self.limit;
        if self.log.len() < 64 {
            self.log.push((size.0, size.1, py_round(frac, 4), ok));
        }
        let now = (self.clock)();
        if rects.is_empty() {
            self.unknown = Some(size);
            self.held += 1;
            match self.held_since {
                None => self.held_since = Some(now),
                Some(since) if now - since > self.max_held_s => {
                    self.tripped = Some(format!(
                        "frames held (unknown size {}x{}) for over {} s",
                        size.0,
                        size.1,
                        crate::pyfmt::py_g(self.max_held_s)
                    ));
                }
                _ => {}
            }
            return false;
        }
        self.held_since = None;
        self.worst = self.worst.max(frac);
        if ok {
            self.passed += 1;
        } else {
            self.blocked += 1;
            self.tripped = Some(format!("{}x{} frame {:.2}% lit outside the target's windows", size.0, size.1, frac * 100.0));
        }
        ok
    }
}

pub fn check(jpeg: &[u8], bx: (i64, i64, i64, i64), limit: f64) -> Result<()> {
    let frac = lit_outside(jpeg, bx)?;
    if frac > limit {
        return Err(Error::runtime(format!(
            "frame shows content outside the target app ({:.1}% lit); refusing to continue",
            frac * 100.0
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::gate::encode_jpeg;
    use image::{Rgb, RgbImage};
    use std::sync::{Arc, Mutex};

    fn rect(im: &mut RgbImage, (x0, y0, x1, y1): (u32, u32, u32, u32), c: [u8; 3]) {
        for y in y0..=y1.min(im.height() - 1) {
            for x in x0..=x1.min(im.width() - 1) {
                im.put_pixel(x, y, Rgb(c));
            }
        }
    }

    fn jpeg(whole: bool) -> Vec<u8> {
        let mut im = RgbImage::new(400, 300);
        rect(&mut im, (250, 150, 380, 280), [255, 255, 255]); // the target app's window
        if whole {
            rect(&mut im, (0, 0, 200, 120), [0x33, 0x66, 0xcc]); // another app
        }
        encode_jpeg(&im, 90).unwrap()
    }

    #[test]
    fn target_app_only_passes() {
        let bx = box_around(&[(260, 160, 100, 20), (260, 240, 40, 20)], 20, 20);
        assert!(lit_outside(&jpeg(false), bx).unwrap() < 0.01);
        check(&jpeg(false), bx, MAX_LIT_OUTSIDE).unwrap();
    }

    #[test]
    fn frame_guard_checks_window_rects_and_fails_closed() {
        let win = [[250, 150, 130, 130]];
        let mut g = FrameGuard::new(&win, None, 0.005);
        assert!(g.check(&jpeg(false)) && !g.check(&jpeg(true)));
        assert_eq!((g.passed, g.blocked), (1, 1));
        assert!(g.tripped.is_some());
        assert!(!g.check(&jpeg(false)));
        assert!(!FrameGuard::new(&[], None, 0.005).check(&jpeg(false)));
    }

    #[test]
    fn frame_guard_drops_new_sizes_until_it_learns_their_rects() {
        let mut g = FrameGuard::new(&[[250, 150, 130, 130]], Some((800, 600)), 0.005);
        assert!(!g.check(&jpeg(false)));
        assert_eq!((g.unknown, g.held), (Some((400, 300)), 1));
        assert!(g.tripped.is_none());
        g.learn((400, 300), &[[250, 150, 130, 130]]);
        assert!(g.unknown.is_none() && g.check(&jpeg(false)) && !g.check(&jpeg(true)));
    }

    #[test]
    fn frames_held_over_two_seconds_trip_the_guard() {
        let now = Arc::new(Mutex::new(100.0));
        let n2 = now.clone();
        let mut g = FrameGuard::new(&[[250, 150, 130, 130]], Some((800, 600)), 0.005).with_clock(move || *n2.lock().unwrap());
        assert!(!g.check(&jpeg(false)) && g.tripped.is_none());
        *now.lock().unwrap() += 1.5;
        assert!(!g.check(&jpeg(false)) && g.tripped.is_none() && !g.held_too_long());
        *now.lock().unwrap() += 1.0;
        assert!(g.held_too_long() && g.tripped.as_ref().unwrap().contains("held") && g.held == 2);
    }

    #[test]
    fn a_passing_frame_resets_the_held_streak() {
        let now = Arc::new(Mutex::new(100.0));
        let n2 = now.clone();
        let mut g = FrameGuard::new(&[[250, 150, 130, 130]], Some((800, 600)), 0.005).with_clock(move || *n2.lock().unwrap());
        g.check(&jpeg(false));
        *now.lock().unwrap() += 1.5;
        g.learn((400, 300), &[[250, 150, 130, 130]]);
        assert!(g.check(&jpeg(false)));
        *now.lock().unwrap() += 1.5;
        assert!(!g.held_too_long());
    }

    #[test]
    fn other_apps_in_frame_fail() {
        let bx = box_around(&[(260, 160, 100, 20), (260, 240, 40, 20)], 20, 20);
        assert!(lit_outside(&jpeg(true), bx).unwrap() > 0.1);
        assert!(check(&jpeg(true), bx, MAX_LIT_OUTSIDE).is_err());
    }

    #[test]
    fn lit_outside_share_uses_only_pixels_outside_the_box() {
        let im = RgbImage::from_pixel(2, 2, Rgb([255, 255, 255]));
        let j = encode_jpeg(&im, 100).unwrap();
        assert!((lit_outside(&j, (0, 0, 0, 0)).unwrap() - 1.0).abs() < 0.05);
    }
}
