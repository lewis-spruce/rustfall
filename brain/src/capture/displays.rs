//! Display enumeration and cursor position (Quartz on macOS).

use crate::error::{Error, Result};
use crate::types::DisplayGeometry;

pub fn list_displays() -> Result<Vec<DisplayGeometry>> {
    #[cfg(target_os = "macos")]
    {
        Ok(crate::act::macos::list_displays())
    }
    #[cfg(windows)]
    {
        crate::act::windows::list_displays()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Err(Error::runtime("display enumeration needs macOS in this build"))
    }
}

pub fn cursor_position() -> Result<(f64, f64)> {
    #[cfg(target_os = "macos")]
    {
        crate::act::macos::cursor_position().ok_or_else(|| Error::runtime("cannot read the cursor position"))
    }
    #[cfg(windows)]
    {
        crate::act::windows::cursor_position()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Err(Error::runtime("cursor position needs macOS in this build"))
    }
}

pub fn display_at(x: f64, y: f64, displays: &[DisplayGeometry]) -> Option<DisplayGeometry> {
    displays.iter().find(|d| d.x <= x && x < d.x + d.width_pt && d.y <= y && y < d.y + d.height_pt).copied()
}

/// index 0 = display under the cursor; 1..N = sorted list (main first).
pub fn pick_display(index: i64) -> Result<DisplayGeometry> {
    let displays = list_displays()?;
    pick_from(&displays, index, cursor_position().ok())
}

pub fn pick_from(displays: &[DisplayGeometry], index: i64, cursor: Option<(f64, f64)>) -> Result<DisplayGeometry> {
    if displays.is_empty() {
        return Err(Error::runtime("no active display: the screen is asleep or locked, wake it and retry"));
    }
    if index > 0 {
        return Ok(displays[(index as usize).min(displays.len()) - 1]);
    }
    Ok(cursor.and_then(|(x, y)| display_at(x, y, displays)).unwrap_or(displays[0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_by_index_and_cursor() {
        let a = DisplayGeometry::new(1, 0.0, 0.0, 1512.0, 982.0, 2.0);
        let mut b = DisplayGeometry::new(2, 1512.0, 0.0, 1920.0, 1080.0, 1.0);
        b.is_main = false;
        let ds = [a, b];
        assert_eq!(pick_from(&ds, 2, None).unwrap().display_id, 2);
        assert_eq!(pick_from(&ds, 9, None).unwrap().display_id, 2);
        assert_eq!(pick_from(&ds, 0, Some((2000.0, 10.0))).unwrap().display_id, 2);
        assert_eq!(pick_from(&ds, 0, Some((-5.0, 10.0))).unwrap().display_id, 1);
        assert!(pick_from(&[], 0, None).is_err());
    }
}
