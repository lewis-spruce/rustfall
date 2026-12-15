//! Freefall's own windows as the drive-mode click check sees them. Ported
//! from `OwnWindows.swift`.
//!
//! AppKit state lives on the main thread, but commands run on the session
//! thread, so the overlay publishes here and the check reads a copy.

use std::collections::BTreeSet;
use std::sync::Mutex;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// Window numbers that ignore mouse events right now.
    pub click_through: BTreeSet<i64>,
    /// Parts of click-through windows that still take clicks (global
    /// points), e.g. the overlay's pill once the pointer reaches it.
    pub taking_clicks: Vec<[f64; 4]>,
}

static STATE: Mutex<Snapshot> = Mutex::new(Snapshot {
    click_through: BTreeSet::new(),
    taking_clicks: Vec::new(),
});

fn state() -> std::sync::MutexGuard<'static, Snapshot> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Record whether window `number` ignores mouse events.
pub fn set(number: i64, ignores_mouse_events: bool) {
    if number <= 0 {
        return;
    }
    let mut s = state();
    if ignores_mouse_events {
        s.click_through.insert(number);
    } else {
        s.click_through.remove(&number);
    }
}

pub fn set_taking_clicks(rects: Vec<[f64; 4]>) {
    state().taking_clicks = rects;
}

pub fn snapshot() -> Snapshot {
    state().clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_click_through_windows_and_clickable_parts() {
        set(0, true);
        set(41, true);
        set(42, true);
        set(42, false);
        set_taking_clicks(vec![[1.0, 2.0, 3.0, 4.0]]);
        let s = snapshot();
        assert!(
            s.click_through.contains(&41)
                && !s.click_through.contains(&42)
                && !s.click_through.contains(&0)
        );
        assert_eq!(s.taking_clicks, vec![[1.0, 2.0, 3.0, 4.0]]);
        set(41, false);
        set_taking_clicks(Vec::new());
    }
}
