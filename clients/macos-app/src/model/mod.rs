//! Everything the app decides without AppKit: settings, history, the
//! disclosure wording, the composer's placement and pill, the companion's
//! motion and the Ember cursor maths.

pub mod buddy;
pub mod composer;
pub mod disclosure;
pub mod dock_geom;
pub mod flow;
pub mod history;
pub mod settings;

/// `--shot` and the UI show this; the talk hotkey is Control+Space.
pub const TALK_SHORTCUT: &str = "⌃Space";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
