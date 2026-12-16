//! Reads from the window server and the workspace: displays, the window list,
//! running apps, the pointer. Ported from `Displays.swift` and `Apps`
//! (AX.swift), and the window rows used by `ScreenCapturer.windowBounds`,
//! `CGEventPoster.windowID` and `Executor.clickStack`.

use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGEvent, CGGetActiveDisplayList,
    CGMainDisplayID, CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID,
    kCGWindowAlpha, kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
};

use rustfall_client_core::protocol::DisplayInfo;

use crate::geometry::{DisplayGeometry, WindowRow};

/// Active displays in global points, main display first.
pub fn displays() -> Vec<DisplayGeometry> {
    let mut count = 0u32;
    // SAFETY: a null list asks for the count only.
    unsafe { CGGetActiveDisplayList(0, std::ptr::null_mut(), &mut count) };
    let mut ids = vec![0 as CGDirectDisplayID; count as usize];
    // SAFETY: `ids` holds `count` entries.
    unsafe { CGGetActiveDisplayList(count, ids.as_mut_ptr(), &mut count) };
    ids.truncate(count as usize);
    let main = CGMainDisplayID();
    ids.sort_by_key(|id| *id != main);
    ids.into_iter().map(geometry).collect()
}

pub fn geometry(id: CGDirectDisplayID) -> DisplayGeometry {
    let b = CGDisplayBounds(id);
    let mode = CGDisplayCopyDisplayMode(id);
    let (w, pw) = (CGDisplayMode::width(mode.as_deref()), CGDisplayMode::pixel_width(mode.as_deref()));
    let scale = if w > 0 { pw as f64 / w as f64 } else { 1.0 };
    DisplayGeometry { id, x: b.origin.x, y: b.origin.y, width_pt: b.size.width, height_pt: b.size.height, scale }
}

pub fn main_display() -> DisplayGeometry {
    geometry(CGMainDisplayID())
}

/// The active display with this id, if any.
pub fn display(id: u32) -> Option<DisplayGeometry> {
    displays().into_iter().find(|d| d.id == id)
}

pub fn containing(x: f64, y: f64) -> Option<DisplayGeometry> {
    displays().into_iter().find(|d| d.contains(x, y))
}

pub fn info(d: &DisplayGeometry) -> DisplayInfo {
    DisplayInfo { id: d.id, width_pt: d.width_pt, height_pt: d.height_pt, scale: d.scale, origin: [d.x, d.y] }
}

/// The pointer in global points.
pub fn pointer() -> (f64, f64) {
    let p = CGEvent::new(None).map(|e| CGEvent::location(Some(&e))).unwrap_or(CGPoint { x: 0.0, y: 0.0 });
    (p.x, p.y)
}

fn number(d: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<CFRetained<CFNumber>> {
    d.get(key)?.downcast::<CFNumber>().ok()
}

/// The window list, front to back. `on_screen_only`: only windows on the
/// current Space and not minimized. Desktop elements are excluded.
pub fn window_rows(on_screen_only: bool) -> Vec<WindowRow> {
    let mut opts = CGWindowListOption::ExcludeDesktopElements;
    opts |= if on_screen_only { CGWindowListOption::OptionOnScreenOnly } else { CGWindowListOption::OptionAll };
    let Some(list) = CGWindowListCopyWindowInfo(opts, kCGNullWindowID) else {
        return Vec::new();
    };
    // SAFETY: CGWindowListCopyWindowInfo returns an array of CFDictionary<CFString, CFType>.
    let list: CFRetained<CFArray<CFDictionary<CFString, CFType>>> = unsafe { CFRetained::cast_unchecked(list) };
    let mut out = Vec::new();
    for d in list.iter() {
        // SAFETY: the kCGWindow* keys are framework constants.
        let (k_pid, k_num, k_layer, k_bounds, k_on, k_alpha, k_owner) = unsafe {
            (
                kCGWindowOwnerPID,
                kCGWindowNumber,
                kCGWindowLayer,
                kCGWindowBounds,
                kCGWindowIsOnscreen,
                kCGWindowAlpha,
                kCGWindowOwnerName,
            )
        };
        let Some(pid) = number(&d, k_pid).and_then(|n| n.as_i32()) else {
            continue;
        };
        let bounds = d.get(k_bounds).and_then(|b| b.downcast::<CFDictionary>().ok()).and_then(|b| {
            let mut r = CGRect::default();
            // SAFETY: `b` is the bounds dictionary; `r` is a valid out pointer.
            unsafe { CGRectMakeWithDictionaryRepresentation(Some(&b), &mut r) }.then_some([
                r.origin.x,
                r.origin.y,
                r.size.width,
                r.size.height,
            ])
        });
        let Some(bounds) = bounds else { continue };
        out.push(WindowRow {
            number: number(&d, k_num).and_then(|n| n.as_i64()).unwrap_or(0),
            pid,
            layer: number(&d, k_layer).and_then(|n| n.as_i64()).unwrap_or(-1),
            bounds,
            on_screen: d.get(k_on).and_then(|b| b.downcast::<CFBoolean>().ok()).is_some_and(|b| b.as_bool()),
            alpha: number(&d, k_alpha).and_then(|n| n.as_f64()).unwrap_or(1.0),
            owner_name: d.get(k_owner).and_then(|s| s.downcast::<CFString>().ok()).map(|s| s.to_string()),
        });
    }
    out
}

/// On-screen normal (layer 0) windows of one process, global points: the
/// windows the Private-mode mask keeps.
pub fn window_bounds(pid: i32) -> Vec<[f64; 4]> {
    window_rows(true).into_iter().filter(|w| w.pid == pid && w.layer == 0).map(|w| w.bounds).collect()
}

/// The target's on-screen window under `p`, else its frontmost normal window.
pub fn window_number(pid: i32, p: (f64, f64)) -> Option<i64> {
    let rows: Vec<WindowRow> = window_rows(true).into_iter().filter(|w| w.pid == pid && w.layer == 0).collect();
    let hit = rows.iter().find(|w| {
        let b = w.bounds;
        p.0 >= b[0] && p.0 < b[0] + b[2] && p.1 >= b[1] && p.1 < b[1] + b[3]
    });
    hit.or(rows.first()).map(|w| w.number)
}

/// A running app, as the workspace knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningApp {
    pub pid: i32,
    pub name: Option<String>,
    pub bundle_id: Option<String>,
    pub executable: Option<String>,
    /// The app bundle on disk, e.g. /Applications/Safari.app.
    pub bundle_path: Option<String>,
}

fn running(a: &NSRunningApplication) -> RunningApp {
    RunningApp {
        pid: a.processIdentifier(),
        name: a.localizedName().map(|s| s.to_string()),
        bundle_id: a.bundleIdentifier().map(|s| s.to_string()),
        executable: a.executableURL().and_then(|u| u.lastPathComponent()).map(|s| s.to_string()),
        bundle_path: a.bundleURL().and_then(|u| u.path()).map(|s| s.to_string()),
    }
}

pub fn running_apps() -> Vec<RunningApp> {
    NSWorkspace::sharedWorkspace().runningApplications().iter().map(|a| running(&a)).collect()
}

/// Pick the app for `query` among `apps`: a pid, else bundle id, then
/// localized name, then executable name (any case). Pure part of [`find_app`].
pub fn pick_app(query: &str, apps: &[RunningApp]) -> Option<RunningApp> {
    if let Ok(pid) = query.trim().parse::<i32>() {
        return apps.iter().find(|a| a.pid == pid).cloned();
    }
    let q = query.trim().to_lowercase();
    let by = |f: fn(&RunningApp) -> Option<&String>| apps.iter().find(|a| f(a).is_some_and(|s| s.to_lowercase() == q)).cloned();
    by(|a| a.bundle_id.as_ref()).or_else(|| by(|a| a.name.as_ref())).or_else(|| by(|a| a.executable.as_ref()))
}

/// The running app for a name, bundle id or pid.
pub fn find_app(query: &str) -> Option<RunningApp> {
    if let Ok(pid) = query.trim().parse::<i32>() {
        return NSRunningApplication::runningApplicationWithProcessIdentifier(pid).map(|a| running(&a));
    }
    pick_app(query, &running_apps())
}

/// Whether `path` is a bundle Finder shows as one file (an app, a package).
pub fn is_package(path: &str) -> bool {
    NSWorkspace::sharedWorkspace().isFilePackageAtPath(&objc2_foundation::NSString::from_str(path))
}

/// Bring `pid`'s app to the front. False if it is not running.
pub fn activate(pid: i32) -> bool {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        .is_some_and(|a| a.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::empty()))
}

/// Bundle id prefixes of the browsers a person might already be looking at.
const BROWSERS: [&str; 10] = [
    "com.apple.Safari",
    "com.google.Chrome",
    "org.mozilla.firefox",
    "company.thebrowser.Browser",
    "com.brave.Browser",
    "com.microsoft.edgemac",
    "app.zen-browser.",
    "com.operasoftware.Opera",
    "com.vivaldi.Vivaldi",
    "org.chromium.Chromium",
];

/// Is this bundle id a web browser? Pure.
pub fn is_browser(bundle_id: &str) -> bool {
    BROWSERS.iter().any(|b| bundle_id.starts_with(b))
}

/// The process whose normal window is in front, from the window list (the
/// workspace's own answer goes stale off the main run loop). Ours excluded.
pub fn front_window_pid() -> Option<i32> {
    let own = std::process::id() as i32;
    window_rows(true).into_iter().find(|r| r.layer == 0 && r.pid != own && r.alpha > 0.0).map(|r| r.pid)
}

/// Where scripted keys go next: an app the opener just brought to the front,
/// and until when. Shared by the opener and the input backend.
pub type FrontHint = std::rc::Rc<std::cell::Cell<Option<(i32, std::time::Instant)>>>;

/// How long a hint is believed.
pub const HINT_TTL: std::time::Duration = std::time::Duration::from_secs(20);

/// The bundle path of the app that opens https links by default.
pub fn default_browser_path() -> Option<String> {
    let url = objc2_foundation::NSURL::URLWithString(&objc2_foundation::NSString::from_str("https://"))?;
    NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(&url)?.path().map(|p| p.to_string())
}

pub fn frontmost_app() -> Option<RunningApp> {
    NSWorkspace::sharedWorkspace().frontmostApplication().map(|a| running(&a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsers_are_told_by_bundle_id() {
        for b in ["com.apple.Safari", "com.google.Chrome.canary", "org.mozilla.firefox", "app.zen-browser.zen"] {
            assert!(is_browser(b), "{b}");
        }
        for n in ["com.apple.finder", "com.microsoft.VSCode", "com.apple.Terminal"] {
            assert!(!is_browser(n), "{n}");
        }
    }

    #[test]
    fn apps_match_bundle_then_name_then_executable() {
        let app = |pid, name: &str, bundle: &str, exe: &str| RunningApp {
            pid,
            name: Some(name.into()),
            bundle_id: Some(bundle.into()),
            executable: Some(exe.into()),
            bundle_path: None,
        };
        let apps = [
            app(1, "Notes", "com.apple.Notes", "Notes"),
            app(2, "Fixture", "dev.fixture", "FixtureApp"),
            app(3, "dev.fixture", "x", "y"),
        ];
        assert_eq!(pick_app("DEV.FIXTURE", &apps).unwrap().pid, 2, "bundle id wins over a name");
        assert_eq!(pick_app("notes", &apps).unwrap().pid, 1);
        assert_eq!(pick_app("fixtureapp", &apps).unwrap().pid, 2);
        assert_eq!(pick_app("3", &apps).unwrap().pid, 3);
        assert_eq!(pick_app("Mail", &apps), None);
    }

    /// Reads only: displays and the window list of this machine.
    #[test]
    fn displays_and_windows_read() {
        let ds = displays();
        let _ = window_rows(true);
        assert!(find_app(&format!("rustfall-no-such-app-{}", std::process::id())).is_none());
        if objc2_core_graphics::CGDisplayIsAsleep(CGMainDisplayID()) {
            eprintln!("skipped: the main display is asleep");
            return;
        }
        assert_eq!(ds[0], main_display());
        assert!(ds[0].scale >= 1.0 && ds[0].width_pt > 0.0);
        assert_eq!(display(ds[0].id), Some(ds[0]));
    }
}
