//! Displays, frame sizes, the Private-mode crop and mask, and the drive-mode
//! click check. Pure: ported from `FreefallCore/Mapping.swift` and
//! `FreefallCore/CapturePlan.swift` (`CaptureSource`), plus the window stack
//! of `Executor.clickStack`.
//!
//! Quartz global points throughout: origin at the main display's top-left,
//! Y down; secondary displays can have negative origins.

use crate::events::{Kind, OsEvent};

/// A display (or a display-like region) in Quartz global points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayGeometry {
    pub id: u32,
    pub x: f64,
    pub y: f64,
    pub width_pt: f64,
    pub height_pt: f64,
    pub scale: f64,
}

impl DisplayGeometry {
    pub fn contains(&self, gx: f64, gy: f64) -> bool {
        gx >= self.x && gx < self.x + self.width_pt && gy >= self.y && gy < self.y + self.height_pt
    }
    pub fn rect(&self) -> [f64; 4] {
        [self.x, self.y, self.width_pt, self.height_pt]
    }
    /// The same display cut to `region` (global points), keeping id and scale.
    pub fn with_region(&self, region: [f64; 4]) -> DisplayGeometry {
        DisplayGeometry {
            id: self.id,
            x: region[0],
            y: region[1],
            width_pt: region[2],
            height_pt: region[3],
            scale: self.scale,
        }
    }
}

/// Size of a frame of `width_pt` x `height_pt` at `scale`, long edge capped at `max_edge` px.
pub fn frame_size(width_pt: f64, height_pt: f64, scale: f64, max_edge: u32) -> (u32, u32) {
    let (pw, ph) = (width_pt * scale, height_pt * scale);
    let long = pw.max(ph);
    let k = if long > max_edge as f64 {
        max_edge as f64 / long
    } else {
        1.0
    };
    (
        ((pw * k).round() as u32).max(1),
        ((ph * k).round() as u32).max(1),
    )
}

pub const MAX_EDGE: u32 = 1280;

/// Frame pixels of a frame showing `area` at `shot` size, to and from global points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShotMapping {
    pub shot_w: u32,
    pub shot_h: u32,
    pub area: DisplayGeometry,
}

impl ShotMapping {
    pub fn new(shot_w: u32, shot_h: u32, area: DisplayGeometry) -> Self {
        ShotMapping {
            shot_w: shot_w.max(1),
            shot_h: shot_h.max(1),
            area,
        }
    }
    /// For a frame of `area` at the default long-edge cap.
    pub fn for_area(area: DisplayGeometry) -> Self {
        let (w, h) = frame_size(area.width_pt, area.height_pt, area.scale, MAX_EDGE);
        ShotMapping::new(w, h, area)
    }
    /// Frame pixel to global point (clamped to the frame), rounded to 0.1 pt.
    pub fn to_global(&self, x: f64, y: f64) -> (f64, f64) {
        let cx = x.clamp(0.0, (self.shot_w - 1) as f64);
        let cy = y.clamp(0.0, (self.shot_h - 1) as f64);
        let gx = self.area.x + (cx + 0.5) * self.area.width_pt / self.shot_w as f64;
        let gy = self.area.y + (cy + 0.5) * self.area.height_pt / self.shot_h as f64;
        ((gx * 10.0).round() / 10.0, (gy * 10.0).round() / 10.0)
    }
    /// Global point to frame pixel, or None when not in the area.
    pub fn to_shot(&self, gx: f64, gy: f64) -> Option<(i64, i64)> {
        let (lx, ly) = (gx - self.area.x, gy - self.area.y);
        if !(lx >= 0.0 && lx < self.area.width_pt && ly >= 0.0 && ly < self.area.height_pt) {
            return None;
        }
        Some((
            (lx * self.shot_w as f64 / self.area.width_pt) as i64,
            (ly * self.shot_h as f64 / self.area.height_pt) as i64,
        ))
    }
    /// A global-point rect to frame pixels `[x, y, w, h]`, not clipped.
    pub fn rect_to_shot(&self, r: [f64; 4]) -> [i64; 4] {
        let sx = self.shot_w as f64 / self.area.width_pt;
        let sy = self.shot_h as f64 / self.area.height_pt;
        let x = ((r[0] - self.area.x) * sx).floor() as i64;
        let y = ((r[1] - self.area.y) * sy).floor() as i64;
        let x2 = ((r[0] + r[2] - self.area.x) * sx).ceil() as i64;
        let y2 = ((r[1] + r[3] - self.area.y) * sy).ceil() as i64;
        [x, y, (x2 - x).max(0), (y2 - y).max(0)]
    }
}

/// One window as ScreenCaptureKit or the window list reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowFlags {
    pub pid: i32,
    pub on_screen: bool,
    pub layer: i64,
}

/// The target is capturable only when that exact process (by pid, not name)
/// has a normal (layer 0) window on screen.
pub fn capturable(pid: i32, windows: &[WindowFlags]) -> bool {
    windows
        .iter()
        .any(|w| w.pid == pid && w.on_screen && w.layer == 0)
}

/// The crop around the target's windows: their bounding box grown by `pad`
/// points, rounded outward and clipped to the display. Windows under 8 pt are
/// ignored; None without a window on this display (or a crop under 16 pt).
pub fn crop_region(windows: &[[f64; 4]], d: &DisplayGeometry, pad: f64) -> Option<DisplayGeometry> {
    let (mut x0, mut y0, mut x1, mut y1) = (
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for r in windows.iter().filter(|r| r[2] >= 8.0 && r[3] >= 8.0) {
        x0 = x0.min(r[0]);
        y0 = y0.min(r[1]);
        x1 = x1.max(r[0] + r[2]);
        y1 = y1.max(r[1] + r[3]);
    }
    if !(x1 > x0 && y1 > y0) {
        return None;
    }
    let cx0 = d.x.max((x0 - pad).floor());
    let cy0 = d.y.max((y0 - pad).floor());
    let cx1 = (d.x + d.width_pt).min((x1 + pad).ceil());
    let cy1 = (d.y + d.height_pt).min((y1 + pad).ceil());
    if cx1 - cx0 < 16.0 || cy1 - cy0 < 16.0 {
        return None;
    }
    Some(d.with_region([cx0, cy0, cx1 - cx0, cy1 - cy0]))
}

/// Frame-pixel rects `[x, y, w, h]` of the target's windows (global points),
/// clipped to the frame. Everything outside them is blacked out before a
/// frame leaves the client. Windows outside the area are dropped.
pub fn mask_rects(windows: &[[f64; 4]], m: &ShotMapping) -> Vec<[i64; 4]> {
    let d = m.area;
    let mut out = Vec::new();
    for r in windows {
        let (x0, y0) = (r[0].max(d.x), r[1].max(d.y));
        let (x1, y1) = (
            (r[0] + r[2]).min(d.x + d.width_pt),
            (r[1] + r[3]).min(d.y + d.height_pt),
        );
        if !(x1 > x0 && y1 > y0) {
            continue;
        }
        let sx = m.shot_w as f64 / d.width_pt;
        let sy = m.shot_h as f64 / d.height_pt;
        let px = ((x0 - d.x) * sx).floor() as i64;
        let py = ((y0 - d.y) * sy).floor() as i64;
        let pw = (m.shot_w as i64 - px).min(((x1 - x0) * sx).ceil() as i64);
        let ph = (m.shot_h as i64 - py).min(((y1 - y0) * sy).ceil() as i64);
        if pw > 0 && ph > 0 {
            out.push([px, py, pw, ph]);
        }
    }
    out
}

/// One on-screen window, whether the target owns it, and the owning app's
/// name (local use only: another app's name never goes to the brain).
#[derive(Debug, Clone, PartialEq)]
pub struct StackedWindow {
    pub rect: [f64; 4],
    pub is_target: bool,
    pub owner: Option<String>,
}

impl StackedWindow {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.rect[0]
            && px < self.rect[0] + self.rect[2]
            && py >= self.rect[1]
            && py < self.rect[1] + self.rect[3]
    }
}

/// One row of the window list (`CGWindowListCopyWindowInfo`), front to back.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowRow {
    pub number: i64,
    pub pid: i32,
    pub layer: i64,
    pub bounds: [f64; 4],
    pub on_screen: bool,
    pub alpha: f64,
    pub owner_name: Option<String>,
}

/// The windows a HID click can land on, front to back. Rows with alpha 0 are
/// dropped. Freefall's own windows are dropped only when they ignore mouse
/// events (`own_click_through`, by window number); the parts of those that
/// still take clicks (`own_taking_clicks`) go on top as blocking.
pub fn click_stack(
    rows: &[WindowRow],
    target: i32,
    own: i32,
    own_click_through: &[i64],
    own_taking_clicks: &[[f64; 4]],
) -> Vec<StackedWindow> {
    let mut out: Vec<StackedWindow> = own_taking_clicks
        .iter()
        .map(|r| StackedWindow {
            rect: *r,
            is_target: false,
            owner: Some("Freefall".into()),
        })
        .collect();
    for w in rows {
        if w.alpha <= 0.0 {
            continue;
        }
        if w.pid == own && own_click_through.contains(&w.number) {
            continue;
        }
        out.push(StackedWindow {
            rect: w.bounds,
            is_target: w.pid == target && w.pid != own,
            owner: w.owner_name.clone(),
        });
    }
    out
}

/// The first point where `planned` would press, release (with a point) or
/// scroll that is not on a visible part of the target's windows, and the
/// window that would take it instead (None: no window there). A press without
/// a point acts at `pointer`; a release without a point is never refused.
pub fn off_target(
    planned: &[OsEvent],
    stack: &[StackedWindow],
    pointer: (f64, f64),
) -> Option<((f64, f64), Option<StackedWindow>)> {
    for e in planned {
        let p = match (e.kind, e.point()) {
            (Kind::MouseDown | Kind::MouseUp | Kind::Scroll, Some(p)) => p,
            (Kind::MouseDown, None) => pointer,
            _ => continue,
        };
        let top = stack.iter().find(|w| w.contains(p.0, p.1));
        if top.map(|w| w.is_target) != Some(true) {
            return Some((p, top.cloned()));
        }
    }
    None
}

/// The windows of `stack` as plain target rects (a test helper and the
/// simple form of the check: every rect belongs to the target).
pub fn target_stack(windows: &[[f64; 4]]) -> Vec<StackedWindow> {
    windows
        .iter()
        .map(|r| StackedWindow {
            rect: *r,
            is_target: true,
            owner: None,
        })
        .collect()
}

/// The `off_target_window` error for the brain, plus a note for the user
/// only. The error never names another app; the note may.
pub fn off_target_message(app: &str, blocker: Option<&StackedWindow>) -> (String, Option<String>) {
    match blocker {
        None => (
            format!(
                "off_target_window: that point is not on a visible part of {app}'s windows (a gap or the border around them); aim inside a visible part of the app"
            ),
            None,
        ),
        Some(b) => {
            let note = match b.owner.as_deref().filter(|n| !n.is_empty()) {
                Some(n) => format!("Blocked by {n}"),
                None => "Blocked by another window".into(),
            };
            (
                "off_target_window: blocked by another app's window".into(),
                Some(note),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{HeldState, to_os};
    use freefall_client_core::lines::parse;
    use freefall_client_core::plan::{Mapping, plan};

    const MAIN: DisplayGeometry = DisplayGeometry {
        id: 1,
        x: 0.0,
        y: 0.0,
        width_pt: 1512.0,
        height_pt: 982.0,
        scale: 2.0,
    };

    #[test]
    fn frame_size_caps_the_long_edge() {
        assert_eq!(frame_size(1512.0, 982.0, 2.0, 1280), (1280, 831));
        assert_eq!(frame_size(800.0, 600.0, 1.0, 1280), (800, 600));
    }

    #[test]
    fn to_global_and_back_and_secondary_displays() {
        let m = ShotMapping::new(1280, 831, MAIN);
        let p = m.to_global(640.0, 415.0);
        assert!((p.0 - 756.6).abs() < 0.2 && (p.1 - 491.0).abs() < 0.6);
        assert_eq!(m.to_shot(p.0, p.1), Some((640, 415)));
        let c = m.to_global(-50.0, 99999.0);
        assert!(c.0 > 0.0 && c.1 < 982.0);
        let left = DisplayGeometry {
            id: 2,
            x: -1920.0,
            y: -200.0,
            width_pt: 1920.0,
            height_pt: 1080.0,
            scale: 1.0,
        };
        let m = ShotMapping::new(1280, 720, left);
        let p = m.to_global(0.0, 0.0);
        assert!((p.0 + 1919.2).abs() < 0.1 && (p.1 + 199.25).abs() < 0.06);
        assert_eq!(m.to_shot(10.0, 10.0), None);
        assert!(left.contains(-5.0, 0.0) && !left.contains(5.0, 0.0));
    }

    #[test]
    fn mask_keeps_only_the_target_windows_on_this_display() {
        let m = ShotMapping::new(1280, 831, MAIN);
        let rects = mask_rects(
            &[
                [1052.0, 570.0, 420.0, 372.0],
                [1400.0, 900.0, 300.0, 300.0],
                [-1600.0, 0.0, 800.0, 600.0],
            ],
            &m,
        );
        assert_eq!(rects.len(), 2);
        assert_eq!((rects[0][0], rects[0][1]), (890, 482));
        assert!(rects[0][0] + rects[0][2] <= 1280 && rects[0][1] + rects[0][3] <= 831);
        assert_eq!(
            (rects[1][0] + rects[1][2], rects[1][1] + rects[1][3]),
            (1280, 831)
        );
        assert!(mask_rects(&[], &m).is_empty());
        // A frame cropped to the app: the mask is in the crop's own pixels.
        let crop = DisplayGeometry {
            id: 1,
            x: 1044.0,
            y: 662.0,
            width_pt: 436.0,
            height_pt: 288.0,
            scale: 2.0,
        };
        let m = ShotMapping::new(872, 576, crop);
        assert_eq!(
            mask_rects(
                &[[1052.0, 670.0, 420.0, 272.0], [100.0, 100.0, 300.0, 200.0]],
                &m
            ),
            vec![[16, 16, 840, 544]]
        );
    }

    #[test]
    fn capturable_matches_the_pid_not_the_name() {
        let w = |pid, on_screen, layer| WindowFlags {
            pid,
            on_screen,
            layer,
        };
        let stray = [w(777, true, 0)];
        assert!(!capturable(501, &stray));
        assert!(!capturable(501, &[w(777, true, 0), w(501, false, 0)]));
        assert!(!capturable(501, &[w(501, true, 25)]));
        assert!(capturable(
            501,
            &[w(501, false, 0), w(501, true, 25), w(501, true, 0)]
        ));
    }

    #[test]
    fn crop_region_is_the_masked_windows_plus_padding() {
        let d = MAIN;
        let one = crop_region(&[[1052.0, 670.0, 420.0, 272.0]], &d, 8.0).unwrap();
        assert_eq!(one, d.with_region([1044.0, 662.0, 436.0, 288.0]));
        let edge = crop_region(&[[1300.0, 900.0, 400.0, 200.0]], &d, 8.0).unwrap();
        assert_eq!(edge, d.with_region([1292.0, 892.0, 220.0, 90.0]));
        let two = crop_region(
            &[
                [100.0, 100.0, 200.0, 100.0],
                [400.0, 300.0, 100.0, 100.0],
                [0.0, 0.0, 4.0, 4.0],
            ],
            &d,
            8.0,
        )
        .unwrap();
        assert_eq!(two, d.with_region([92.0, 92.0, 416.0, 316.0]));
        assert_eq!(crop_region(&[], &d, 8.0), None);
        assert_eq!(
            crop_region(&[[5000.0, 5000.0, 300.0, 300.0]], &d, 8.0),
            None
        );
    }

    fn planned(line: &str) -> Vec<OsEvent> {
        let id = Mapping {
            region: [0.0, 0.0, 1000.0, 1000.0],
            frame: [1000, 1000],
        };
        to_os(
            &plan(&parse(line).unwrap(), &id).unwrap(),
            &HeldState::default(),
        )
        .unwrap()
    }

    #[test]
    fn off_target_finds_gap_and_padding_points() {
        let stack = target_stack(&[[100.0, 100.0, 200.0, 100.0], [400.0, 100.0, 100.0, 100.0]]);
        let off = |line: &str| off_target(&planned(line), &stack, (150.0, 150.0)).map(|(p, _)| p);
        assert_eq!(off("click 150 150"), None);
        assert_eq!(off("click 450 199 right x2"), None);
        assert_eq!(off("click 350 150"), Some((350.5, 150.5)));
        assert_eq!(off("click 96 150"), Some((96.5, 150.5)));
        assert_eq!(off("click 300 150"), Some((300.5, 150.5)));
        assert!(off("double 150 204").is_some());
        assert!(off("scroll 350 150 0 120").is_some());
        assert_eq!(off("drag 150 150 450 150"), None);
        assert_eq!(off("drag 150 150 350 150"), Some((350.5, 150.5)));
        assert_eq!(off("move 350 150"), None);
        // A press without a point lands at the pointer; a bare release is never refused.
        let down = [OsEvent::new(Kind::MouseDown)];
        assert!(off_target(&down, &stack, (350.0, 150.0)).is_some());
        assert!(off_target(&down, &stack, (450.0, 150.0)).is_none());
        assert!(off_target(&[OsEvent::new(Kind::MouseUp)], &stack, (350.0, 150.0)).is_none());
    }

    #[test]
    fn off_target_refuses_points_covered_by_another_app() {
        let target = StackedWindow {
            rect: [100.0, 100.0, 400.0, 300.0],
            is_target: true,
            owner: Some("FixtureApp".into()),
        };
        let on_top = StackedWindow {
            rect: [200.0, 150.0, 100.0, 100.0],
            is_target: false,
            owner: Some("Slack".into()),
        };
        let behind = StackedWindow {
            rect: [0.0, 0.0, 1000.0, 1000.0],
            is_target: false,
            owner: None,
        };
        let stack = vec![on_top.clone(), target.clone(), behind.clone()];
        let ev = |kind, x, y| {
            let mut e = OsEvent::new(kind);
            e.x = Some(x);
            e.y = Some(y);
            e
        };
        let off = |x, y, s: &[StackedWindow]| {
            off_target(&[ev(Kind::MouseDown, x, y)], s, (0.0, 0.0)).is_some()
        };
        assert!(off(250.0, 200.0, &stack));
        assert!(off(200.0, 150.0, &stack));
        assert!(!off(150.0, 200.0, &stack));
        assert!(!off(300.0, 250.0, &stack));
        assert!(off(50.0, 50.0, &stack));
        assert!(off_target(&[ev(Kind::Scroll, 250.0, 200.0)], &stack, (0.0, 0.0)).is_some());
        assert!(!off(
            250.0,
            200.0,
            &[target.clone(), on_top.clone(), behind.clone()]
        ));
        let (_, blocker) = off_target(
            &[
                ev(Kind::MouseDown, 150.0, 200.0),
                ev(Kind::MouseUp, 250.0, 200.0),
            ],
            &stack,
            (0.0, 0.0),
        )
        .unwrap();
        let (error, note) = off_target_message("FixtureApp", blocker.as_ref());
        assert_eq!(error, "off_target_window: blocked by another app's window");
        assert_eq!(note.as_deref(), Some("Blocked by Slack"));
        assert!(
            off_target_message("FixtureApp", None)
                .0
                .contains("FixtureApp's windows")
        );
    }

    #[test]
    fn click_stack_drops_invisible_and_click_through_own_windows() {
        let row = |number, pid, alpha, owner: &str| WindowRow {
            number,
            pid,
            layer: 0,
            bounds: [0.0, 0.0, 100.0, 100.0],
            on_screen: true,
            alpha,
            owner_name: Some(owner.into()),
        };
        let rows = [
            row(1, 99, 1.0, "Freefall"),
            row(2, 99, 1.0, "Freefall"),
            row(3, 7, 0.0, "Ghost"),
            row(4, 42, 1.0, "FixtureApp"),
        ];
        let s = click_stack(&rows, 42, 99, &[1], &[[5.0, 5.0, 10.0, 10.0]]);
        let owners: Vec<_> = s
            .iter()
            .map(|w| (w.owner.clone().unwrap(), w.is_target))
            .collect();
        assert_eq!(
            owners,
            [
                ("Freefall".into(), false),
                ("Freefall".into(), false),
                ("FixtureApp".to_string(), true)
            ]
        );
    }
}
