//! Pixel work on a captured frame before it is encoded: the Private-mode mask
//! and the change gate. Pure: ported from `FreefallClient/FrameGate.swift` and
//! the masking half of `ScreenCapturer.maskedJPEG`.
//!
//! Buffers are 32-bit BGRA (or RGBA: only the luma weights differ), top row
//! first, `bytes_per_row` apart.

/// A frame's pixels. The fields are private so `data` always holds at least
/// `height` rows of `bytes_per_row >= width * 4` bytes: CoreGraphics draws
/// straight into it.
#[derive(Debug, Clone, PartialEq)]
pub struct Pixels {
    width: usize,
    height: usize,
    bytes_per_row: usize,
    /// BGRA, premultiplied or not; alpha is ignored.
    data: Vec<u8>,
}

impl Pixels {
    pub fn new(width: usize, height: usize) -> Self {
        Pixels { width, height, bytes_per_row: width * 4, data: vec![0; width * height * 4] }
    }

    /// Wrap an existing buffer. None unless rows are at least `width * 4`
    /// bytes and `data` holds `height` of them.
    pub fn from_raw(width: usize, height: usize, bytes_per_row: usize, data: Vec<u8>) -> Option<Self> {
        let row_ok = width.checked_mul(4).is_some_and(|min| bytes_per_row >= min);
        let len_ok = height.checked_mul(bytes_per_row).is_some_and(|need| data.len() >= need);
        (row_ok && len_ok).then_some(Pixels { width, height, bytes_per_row, data })
    }

    pub fn width(&self) -> usize {
        self.width
    }
    pub fn height(&self) -> usize {
        self.height
    }
    pub fn bytes_per_row(&self) -> usize {
        self.bytes_per_row
    }
    pub fn data(&self) -> &[u8] {
        &self.data
    }
    /// The bytes, for writing in place; the length cannot change.
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Black out everything outside `rects` (frame pixels `[x, y, w, h]`).
    /// Returns how many rects were kept (inside the frame); 0 means the frame
    /// shows nothing of the target and must not be sent.
    pub fn mask(&mut self, rects: &[[i64; 4]]) -> usize {
        let (w, h) = (self.width as i64, self.height as i64);
        let clipped: Vec<[i64; 4]> = rects
            .iter()
            .filter_map(|r| {
                let (x0, y0) = (r[0].max(0), r[1].max(0));
                let (x1, y1) = ((r[0] + r[2]).min(w), (r[1] + r[3]).min(h));
                (x1 > x0 && y1 > y0).then_some([x0, y0, x1, y1])
            })
            .collect();
        for y in 0..h {
            let row = &mut self.data[y as usize * self.bytes_per_row..][..self.width * 4];
            let mut x = 0;
            while x < w {
                let keep = clipped.iter().find(|r| y >= r[1] && y < r[3] && x >= r[0] && x < r[2]);
                match keep {
                    Some(r) => x = r[2],
                    None => {
                        // Black up to the next kept span on this row (or the end).
                        let next = clipped.iter().filter(|r| y >= r[1] && y < r[3] && r[0] > x).map(|r| r[0]).min().unwrap_or(w);
                        for px in x..next {
                            let o = px as usize * 4;
                            row[o] = 0;
                            row[o + 1] = 0;
                            row[o + 2] = 0;
                            row[o + 3] = 255;
                        }
                        x = next;
                    }
                }
            }
        }
        clipped.len()
    }

    /// Luma of one pixel (BGRA weights, as the gate uses).
    pub fn luma(&self, x: usize, y: usize) -> u8 {
        let o = y * self.bytes_per_row + x * 4;
        ((self.data[o] as u32 * 29 + self.data[o + 1] as u32 * 150 + self.data[o + 2] as u32 * 77) >> 8) as u8
    }
}

/// Cheap change detection: a dense 256 x 160 luma grid per frame; a frame
/// counts as changed when any point moves by more than `threshold`. The
/// baseline only moves when a change is reported, so slow drifts add up.
#[derive(Debug, Clone)]
pub struct FrameGate {
    pub threshold: i32,
    last: Option<Vec<u8>>,
}

impl Default for FrameGate {
    fn default() -> Self {
        FrameGate::new(6)
    }
}

impl FrameGate {
    pub const COLS: usize = 256;
    pub const ROWS: usize = 160;

    pub fn new(threshold: i32) -> Self {
        FrameGate { threshold, last: None }
    }

    /// Sample the luma grid at cell centres.
    pub fn grid(p: &Pixels) -> Vec<u8> {
        let (w, h) = (p.width.max(1), p.height.max(1));
        let mut out = vec![0u8; Self::COLS * Self::ROWS];
        let xs: Vec<usize> = (0..Self::COLS).map(|c| (w - 1).min((c * w + w / 2) / Self::COLS)).collect();
        for r in 0..Self::ROWS {
            let y = (h - 1).min((r * h + h / 2) / Self::ROWS);
            for (c, x) in xs.iter().enumerate() {
                out[r * Self::COLS + c] = p.luma(*x, y);
            }
        }
        out
    }

    /// Feed a grid; None when unchanged, else the changed rect `[x, y, w, h]`
    /// in a `width` x `height` frame (the whole frame the first time).
    pub fn feed(&mut self, grid: &[u8], width: u32, height: u32) -> Option<[i64; 4]> {
        let Some(prev) = self.last.as_ref().filter(|p| p.len() == grid.len()) else {
            self.last = Some(grid.to_vec());
            return Some([0, 0, width as i64, height as i64]);
        };
        let (mut min_c, mut min_r, mut max_c, mut max_r) = (usize::MAX, usize::MAX, None::<usize>, 0usize);
        for (i, (a, b)) in grid.iter().zip(prev).enumerate() {
            if (*a as i32 - *b as i32).abs() > self.threshold {
                let (r, c) = (i / Self::COLS, i % Self::COLS);
                min_c = min_c.min(c);
                max_c = Some(max_c.map_or(c, |m: usize| m.max(c)));
                min_r = min_r.min(r);
                max_r = max_r.max(r);
            }
        }
        let max_c = max_c?;
        self.last = Some(grid.to_vec());
        let cw = width as f64 / Self::COLS as f64;
        let rh = height as f64 / Self::ROWS as f64;
        let x = (min_c as f64 * cw) as i64;
        let y = (min_r as f64 * rh) as i64;
        Some([x, y, ((max_c + 1) as f64 * cw) as i64 - x, ((max_r + 1) as f64 * rh) as i64 - y])
    }

    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_gradual_changes_against_the_last_changed_frame() {
        let mut gate = FrameGate::new(6);
        let mut grid = vec![80u8; FrameGate::COLS * FrameGate::ROWS];
        let cell = 10 * FrameGate::COLS + 9;
        assert_eq!(gate.feed(&grid, 1280, 800), Some([0, 0, 1280, 800]));
        grid[cell] = 84;
        assert_eq!(gate.feed(&grid, 1280, 800), None);
        grid[cell] = 88;
        assert_eq!(gate.feed(&grid, 1280, 800), Some([45, 50, 5, 5]));
        assert_eq!(gate.feed(&grid, 1280, 800), None);
        gate.reset();
        assert_eq!(gate.feed(&grid, 1280, 800), Some([0, 0, 1280, 800]));
    }

    fn gray(w: usize, h: usize, f: impl Fn(usize, usize) -> u8) -> Pixels {
        let mut p = Pixels::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let v = f(x, y);
                let o = y * p.bytes_per_row + x * 4;
                p.data[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        p
    }

    #[test]
    fn from_raw_refuses_short_buffers() {
        assert!(Pixels::from_raw(4, 2, 16, vec![0; 32]).is_some());
        assert!(Pixels::from_raw(4, 2, 20, vec![0; 40]).is_some(), "padded rows");
        assert!(Pixels::from_raw(4, 2, 16, vec![0; 31]).is_none(), "one byte short");
        assert!(Pixels::from_raw(4, 2, 12, vec![0; 32]).is_none(), "row narrower than width * 4");
        assert!(Pixels::from_raw(usize::MAX, 2, 16, vec![0; 32]).is_none(), "overflow");
        assert!(Pixels::from_raw(4, usize::MAX, 16, vec![0; 32]).is_none(), "overflow");
    }

    #[test]
    fn grid_sees_a_small_change() {
        let a = gray(1280, 800, |_, _| 200);
        let b = gray(1280, 800, |x, y| if (640..648).contains(&x) && (400..408).contains(&y) { 20 } else { 200 });
        let mut gate = FrameGate::default();
        gate.feed(&FrameGate::grid(&a), 1280, 800);
        let r = gate.feed(&FrameGate::grid(&b), 1280, 800).expect("an 8 px change is seen");
        assert!(r[0] <= 640 && r[0] + r[2] >= 645 && r[1] <= 400 && r[1] + r[3] >= 405, "{r:?}");
    }

    /// The Private-mode mask on a worst-case capture: a bright shadow, the
    /// pointer over the border and bright content all around the window.
    #[test]
    fn everything_outside_the_window_is_black_and_the_window_survives() {
        let (w, h) = (872, 576);
        let b = (16usize, 16usize, 856usize, 560usize);
        let mut p = gray(w, h, |x, y| {
            let inside = x >= b.0 && x < b.2 && y >= b.1 && y < b.3;
            if inside {
                if y > b.1 + 40 && y < b.1 + 60 && x > b.0 + 40 && x < b.0 + 200 { 235 } else { 35 }
            } else if x >= b.2 && x < b.2 + 20 && y >= b.3 - 40 {
                250
            } else {
                220
            }
        });
        assert_eq!(p.mask(&[[16, 16, 840, 544]]), 1);
        for y in 0..h {
            for x in 0..w {
                let inside = x >= b.0 && x < b.2 && y >= b.1 && y < b.3;
                if !inside {
                    assert_eq!(p.luma(x, y), 0, "lit at {x},{y}");
                }
            }
        }
        assert!(p.luma(100, 66) > 200, "the window's text survives");
        // Two windows, and one off the frame: only the kept spans stay.
        let mut q = gray(100, 10, |_, _| 200);
        assert_eq!(q.mask(&[[10, 0, 10, 10], [50, 0, 10, 10], [500, 0, 10, 10]]), 2);
        let lit: Vec<usize> = (0..100).filter(|x| q.luma(*x, 5) > 0).collect();
        assert_eq!(lit, (10..20).chain(50..60).collect::<Vec<_>>());
        // No window in the frame: nothing kept, everything black.
        let mut none = gray(50, 50, |_, _| 220);
        assert_eq!(none.mask(&[[-100, -100, 10, 10]]), 0);
        assert_eq!(none.luma(25, 25), 0);
    }
}
