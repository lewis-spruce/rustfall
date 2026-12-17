//! rustfall client backends on a headless Chromium, and an eval harness.
//!
//! [`backends`] implements the client's OS seams (capture, accessibility,
//! input, opener, process probe) on one headless page driven over the
//! Chrome DevTools Protocol ([`chrome`]). The whole client session from
//! `rustfall-client-core` runs unchanged on top, so the real brain plans
//! against real pages, and nothing touches the user's desktop, pointer,
//! keyboard or logged-in accounts.
//!
//! [`sites`] serves the mock sites on loopback.

pub mod b64;
pub mod backends;
pub mod chrome;
pub mod input;
pub mod keys;
pub mod sites;
pub mod web;

pub const CLIENT_NAME: &str = "rustfall-browser/0.1";
