//! Freefall client for macOS: ScreenCaptureKit capture, the Accessibility
//! API, CGEvent input, a listen-only tap for Esc-to-stop and takeover, the
//! microphone, on-device speech, the login Keychain and the local brain
//! process, all on the shared `freefall-client-core` session.
//!
//! The menu-bar app drives [`session::start`] with [`real_backends`]; the
//! headless `freefall-macos` binary does the same from the command line, and
//! with [`fake_backends`] for `--fake`.

pub mod audio;
pub mod ax_map;
pub mod brain_launch;
pub mod events;
pub mod frame;
pub mod geometry;
pub mod keyboard_layout;
pub mod keychain;
pub mod keys;
pub mod open;
pub mod own_windows;
pub mod permissions;
pub mod process;
pub mod session;
pub mod speech;
pub mod takeover;

#[cfg(target_os = "macos")]
pub mod ax;
#[cfg(target_os = "macos")]
pub mod brain_process;
#[cfg(target_os = "macos")]
pub mod capture;
#[cfg(target_os = "macos")]
pub mod input;
#[cfg(target_os = "macos")]
pub mod poster;
#[cfg(target_os = "macos")]
pub mod sys;
#[cfg(target_os = "macos")]
pub mod tap;

use freefall_client_core::backend::Backends;
use freefall_client_core::fakes;
use freefall_client_core::privacy::{CaptureScope, TargetBinding};
#[cfg(target_os = "macos")]
use freefall_client_core::protocol::Mode;

/// `client` in session.create.
pub const CLIENT_NAME: &str = "freefall-macos/0.1";

/// The app instance a Private-mode session is bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub binding: TargetBinding,
    /// The display its frontmost window is on.
    pub display: u32,
}

impl Target {
    pub fn scope(&self) -> CaptureScope {
        CaptureScope::Private {
            display: self.display,
            binding: self.binding,
            name: self.name.clone(),
        }
    }
}

/// Full-screen capture of the main display.
#[cfg(target_os = "macos")]
pub fn full_screen() -> CaptureScope {
    CaptureScope::FullScreen {
        display: sys::main_display().id,
    }
}

/// Bind to a running app by name, bundle id or pid (pid plus start time).
#[cfg(target_os = "macos")]
pub fn resolve_target(query: &str) -> Result<Target, String> {
    let app = sys::find_app(query).ok_or_else(|| format!("no running app matches {query:?}"))?;
    let binding = process::binding_of(app.pid).ok_or("the app exited")?;
    let display = sys::window_bounds(app.pid)
        .first()
        .and_then(|b| sys::containing(b[0] + b[2] / 2.0, b[1] + b[3] / 2.0))
        .unwrap_or_else(sys::main_display)
        .id;
    Ok(Target {
        name: app.name.unwrap_or_else(|| query.to_string()),
        binding,
        display,
    })
}

/// The macOS backends for one session. Build them on the session thread.
#[cfg(target_os = "macos")]
pub fn real_backends(mode: Mode, target: Option<&Target>) -> Result<Backends, String> {
    let name = target.map(|t| t.name.as_str()).unwrap_or("");
    Ok(Backends {
        capture: Box::new(capture::MacCapture::new(target.map(|t| t.binding))),
        ax: Box::new(ax::MacAccessibility::new(mode)),
        input: Box::new(input::MacInput::new(mode, target.is_some(), name)),
        probe: Box::new(process::MacProbe),
        open: Box::new(open::MacOpener {
            target_name: name.to_string(),
        }),
    })
}

/// The core's fake backends (fixture frame, scripted tree, input recorder):
/// nothing on this machine is captured, touched or opened.
pub fn fake_backends(target: Option<TargetBinding>) -> Backends {
    fakes::backends(target).0
}
