//! Screenshot pixels <-> global display points. Pure math.
//!
//! The model sees a downscaled screenshot of one display (W x H pixels).
//! CGEvent wants Quartz global points: origin at the main display's top-left,
//! Y down, secondary displays offset by their bounds origin (which can be
//! negative). Retina is handled by mapping to points, never backing pixels.

use crate::pyfmt::py_round;
use crate::types::{DisplayGeometry, Frame};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    pub shot_w: i64,
    pub shot_h: i64,
    pub origin_x: f64,
    pub origin_y: f64,
    pub width_pt: f64,
    pub height_pt: f64,
    pub display_id: u32,
}

impl Mapping {
    pub fn new(shot_w: i64, shot_h: i64, origin_x: f64, origin_y: f64, width_pt: f64, height_pt: f64) -> Self {
        Mapping { shot_w, shot_h, origin_x, origin_y, width_pt, height_pt, display_id: 0 }
    }

    pub fn for_frame(frame: &Frame) -> Self {
        let d = frame
            .display
            .unwrap_or_else(|| DisplayGeometry::new(0, 0.0, 0.0, frame.width as f64, frame.height as f64, 1.0));
        Mapping {
            shot_w: frame.width as i64,
            shot_h: frame.height as i64,
            origin_x: d.x,
            origin_y: d.y,
            width_pt: d.width_pt,
            height_pt: d.height_pt,
            display_id: d.display_id,
        }
    }

    pub fn to_global(&self, x: f64, y: f64) -> (f64, f64) {
        let x = x.max(0.0).min((self.shot_w - 1) as f64);
        let y = y.max(0.0).min((self.shot_h - 1) as f64);
        let gx = self.origin_x + (x + 0.5) * self.width_pt / self.shot_w as f64;
        let gy = self.origin_y + (y + 0.5) * self.height_pt / self.shot_h as f64;
        (py_round(gx, 1), py_round(gy, 1))
    }

    /// Global point -> screenshot pixel, or None if not on this display.
    pub fn to_shot(&self, gx: f64, gy: f64) -> Option<(i64, i64)> {
        let (lx, ly) = (gx - self.origin_x, gy - self.origin_y);
        if !(0.0 <= lx && lx < self.width_pt && 0.0 <= ly && ly < self.height_pt) {
            return None;
        }
        Some(((lx * self.shot_w as f64 / self.width_pt) as i64, (ly * self.shot_h as f64 / self.height_pt) as i64))
    }

    pub fn scale_delta(&self, dx: f64, dy: f64) -> (f64, f64) {
        (dx * self.width_pt / self.shot_w as f64, dy * self.height_pt / self.shot_h as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETINA: Mapping = Mapping {
        shot_w: 1280,
        shot_h: 831,
        origin_x: 0.0,
        origin_y: 0.0,
        width_pt: 1512.0,
        height_pt: 982.0,
        display_id: 0,
    };

    #[test]
    fn retina_mapping_to_points() {
        let (x, y) = RETINA.to_global(640.0, 415.0);
        assert!((x - 756.6).abs() < 1.0 && (y - 491.0).abs() < 1.0);
        assert_eq!(RETINA.to_global(0.0, 0.0), (0.6, 0.6));
        let (gx, gy) = RETINA.to_global(5000.0, -5.0);
        assert!(gx < 1512.0 && gy < 1.0);
    }

    #[test]
    fn secondary_display_with_negative_origin() {
        let m = Mapping::new(1280, 720, -1920.0, -200.0, 1920.0, 1080.0);
        let (gx, gy) = m.to_global(0.0, 0.0);
        assert!(gx < -1918.0 && gy < -198.0);
        assert_eq!(m.to_shot(gx, gy), Some((0, 0)));
        assert_eq!(m.to_shot(10.0, 10.0), None);
    }

    #[test]
    fn mapping_from_frame() {
        let d = DisplayGeometry::new(7, 100.0, 50.0, 1000.0, 500.0, 2.0);
        let f = Frame::new(vec![], 500, 250, 0.0).with_display(d);
        assert_eq!(Mapping::for_frame(&f).to_global(250.0, 125.0), (601.0, 301.0));
    }
}
