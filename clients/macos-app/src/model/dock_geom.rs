//! Where the arrow goes when it flies into the Dock icon, as pure maths:
//! the icon's square from the Dock's own frame, or, when the Dock does not
//! say (it is hidden, or accessibility is off), from the Dock's settings.

/// Which screen edge the Dock sits on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Edge {
    #[default]
    Bottom,
    Left,
    Right,
}

impl Edge {
    /// `defaults read com.apple.dock orientation`.
    pub fn parse(s: &str) -> Edge {
        match s.trim() {
            "left" => Edge::Left,
            "right" => Edge::Right,
            _ => Edge::Bottom,
        }
    }
}

/// What the Dock's settings say.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DockPrefs {
    pub edge: Edge,
    /// `tilesize`: the icon's side in points before magnification.
    pub tile: f64,
    pub autohide: bool,
}

impl Default for DockPrefs {
    fn default() -> Self {
        DockPrefs { edge: Edge::Bottom, tile: 64.0, autohide: false }
    }
}

/// The gap between the screen edge and the icons of a shown Dock.
const MARGIN: f64 = 8.0;

/// Where the arrow's tip sits in the icon, as fractions of its side, and
/// its height (the app icon's artwork: assets and `ui/dock.rs`).
pub const ICON_TIP: (f64, f64) = (0.305, 0.242);
pub const ICON_HEIGHT: f64 = 0.54;

/// The icon's square `[x, y, w, h]` from the Dock tile's frame: centred on
/// it, as wide as its shorter side. None for a frame that cannot be an
/// icon (empty, huge, not a number): the Dock then says nothing useful.
pub fn icon_square(frame: [f64; 4]) -> Option<[f64; 4]> {
    let [x, y, w, h] = frame;
    if !frame.iter().all(|v| v.is_finite()) {
        return None;
    }
    let side = w.min(h);
    if !(12.0..=512.0).contains(&side) {
        return None;
    }
    Some([x + (w - side) / 2.0, y + (h - side) / 2.0, side, side])
}

/// Where the icon is when only the settings are known. `screen` is the
/// display the Dock is on, `[x, y, w, h]` in Quartz points. The icon's
/// place along the edge is the middle, the one place no tile list is
/// needed for. A hidden Dock has no icon on screen: the square sits on the
/// edge, half in, so the arrow flies to the same spot both ways and fades
/// there.
pub fn fallback_square(prefs: DockPrefs, screen: [f64; 4]) -> [f64; 4] {
    let side = if prefs.tile.is_finite() { prefs.tile.clamp(16.0, 128.0) } else { 64.0 };
    let [sx, sy, sw, sh] = screen;
    let gap = if prefs.autohide { -side / 2.0 } else { MARGIN };
    match prefs.edge {
        Edge::Bottom => [sx + (sw - side) / 2.0, sy + sh - side - gap, side, side],
        Edge::Left => [sx + gap, sy + (sh - side) / 2.0, side, side],
        Edge::Right => [sx + sw - side - gap, sy + (sh - side) / 2.0, side, side],
    }
}

/// The arrow's tip and height for an icon square.
pub fn tip_and_height(square: [f64; 4]) -> ((f64, f64), f64) {
    let side = square[2];
    ((square[0] + side * ICON_TIP.0, square[1] + side * ICON_TIP.1), side * ICON_HEIGHT)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: [f64; 4] = [0.0, 0.0, 1512.0, 982.0];

    #[test]
    fn the_icon_is_the_docks_tile_made_square_about_its_middle() {
        assert_eq!(icon_square([700.0, 900.0, 64.0, 64.0]), Some([700.0, 900.0, 64.0, 64.0]));
        // A tile wider than tall (padding along the Dock): same middle, shorter side.
        assert_eq!(icon_square([700.0, 900.0, 80.0, 64.0]), Some([708.0, 900.0, 64.0, 64.0]));
        for bad in [[0.0, 0.0, 0.0, 64.0], [0.0, 0.0, 4000.0, 3000.0], [f64::NAN, 0.0, 64.0, 64.0]] {
            assert_eq!(icon_square(bad), None);
        }
    }

    #[test]
    fn the_tip_sits_where_the_artwork_puts_it() {
        let (tip, h) = tip_and_height([100.0, 200.0, 100.0, 100.0]);
        assert!((tip.0 - 130.5).abs() < 1e-9 && (tip.1 - 224.2).abs() < 1e-9);
        assert!((h - 54.0).abs() < 1e-9);
        // Magnified: the same fractions of a bigger side.
        let (_, big) = tip_and_height([0.0, 0.0, 128.0, 128.0]);
        assert!((big - 69.12).abs() < 1e-9);
    }

    #[test]
    fn a_shown_dock_without_its_frame_is_found_by_its_edge() {
        let at = |edge, tile| fallback_square(DockPrefs { edge, tile, autohide: false }, SCREEN);
        assert_eq!(at(Edge::Bottom, 48.0), [732.0, 982.0 - 48.0 - 8.0, 48.0, 48.0]);
        assert_eq!(at(Edge::Left, 48.0), [8.0, 467.0, 48.0, 48.0]);
        assert_eq!(at(Edge::Right, 48.0), [1512.0 - 48.0 - 8.0, 467.0, 48.0, 48.0]);
        // A second display: the square follows its origin, never the main screen.
        let second = [1512.0, -200.0, 1920.0, 1080.0];
        let s = fallback_square(DockPrefs::default(), second);
        assert_eq!(s, [1512.0 + 928.0, -200.0 + 1080.0 - 64.0 - 8.0, 64.0, 64.0]);
        // Nonsense sizes are clamped, not trusted.
        assert_eq!(at(Edge::Bottom, f64::NAN)[2], 64.0);
        assert_eq!(at(Edge::Bottom, 9999.0)[2], 128.0);
    }

    #[test]
    fn a_hidden_dock_gets_the_edge_middle_and_the_same_spot_both_ways() {
        let prefs = DockPrefs { edge: Edge::Bottom, tile: 64.0, autohide: true };
        let sq = fallback_square(prefs, SCREEN);
        assert_eq!(sq, [724.0, 982.0 - 32.0, 64.0, 64.0], "half the square past the edge, centred");
        assert_eq!(fallback_square(prefs, SCREEN), sq, "deterministic: launch and return agree");
        assert_eq!(Edge::parse("left\n"), Edge::Left);
        assert_eq!(Edge::parse("whatever"), Edge::Bottom);
    }
}
