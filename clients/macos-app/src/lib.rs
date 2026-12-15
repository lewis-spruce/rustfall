//! rustfall menu-bar app: the status item and composer, onboarding, settings
//! and history (one bundled web UI in a WKWebView), the companion overlay
//! (native AppKit, drawing the Ember cursor), push to talk on ⌃Space, and
//! the local brain. Sessions run through `rustfall_macos::session`.
//!
//! [`model`] is pure and unit tested; [`ui`] is the AppKit shell around it.

#[path = "../../../assets/cursors/mod.rs"]
pub mod cursors;

pub mod model;

#[cfg(target_os = "macos")]
pub mod ui;
