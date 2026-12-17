//! `rustfall-app --shot NAME [--theme light|dark] [--frame-file PATH]`:
//! render one window with sample data so the design can be compared with
//! the Swift app's shots. No brain, no microphone, no hotkey, nothing saved.
//! Names: composer (the cursor in its slot), composer-draft,
//! composer-thinking, composer-pop-NN and composer-return-NN (percent
//! through the flight out of the slot or back), composer-working,
//! composer-adding, composer-queued, composer-stuck, composer-timeout,
//! composer-declined, composer-error, composer-listening, settings-memory,
//! onboarding, onboarding-model, onboarding-share, onboarding-try,
//! onboarding-sayhi, disclosure, settings, settings-models, history, overlay,
//! overlay-thinking, overlay-launch-NN and overlay-return-NN (NN percent
//! through a Dock launch, or through the flight back into the Dock).

use std::ptr::NonNull;

use block2::RcBlock;
use objc2_app_kit::{NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{MainThreadMarker, NSTimer};

use super::app::{self, App, Launch};

pub fn run(name: &str, theme: Option<&str>, frame_file: Option<String>) {
    let mtm = MainThreadMarker::new().expect("main thread");
    let ns = NSApplication::sharedApplication(mtm);
    ns.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    // SAFETY: framework appearance names.
    let appearance = unsafe {
        NSAppearance::appearanceNamed(if theme == Some("dark") { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua })
    };
    ns.setAppearance(appearance.as_deref());
    let page = match name {
        "onboarding-model" => Some(3),
        "onboarding-share" => Some(4),
        "onboarding-try" => Some(5),
        "onboarding-sayhi" => Some(6),
        "onboarding" => Some(1),
        _ => None,
    };
    let mut a = App::new(mtm, Launch { demo: true });
    a.sample();
    app::install(a);
    let number = app::with(|a| {
        if name.starts_with("overlay") {
            a.shot_overlay(name == "overlay-thinking", launch_shot(name))
        } else {
            a.shot_window(name)
        }
    })
    .unwrap_or(0);
    // The overlay and the composer's glass show what is behind them:
    // capture the stage's rect (`-R`) instead of one window.
    let staged = name.starts_with("overlay") || name.starts_with("composer");
    let out = if staged { app::with(|a| a.stage_rect()).unwrap_or_default() } else { number.to_string() };
    let started = std::time::Instant::now();
    let shot = name.to_string();
    let block = RcBlock::new(move |_t: NonNull<NSTimer>| {
        app::with(|a| a.shot_tick(page, &shot));
        let s = started.elapsed().as_secs_f64();
        if s > 1.5
            && let Some(p) = &frame_file
            && !std::path::Path::new(p).metadata().is_ok_and(|m| m.len() > 0)
        {
            let _ = std::fs::write(p, &out);
            println!("window {out}");
        }
        if s > 4.0 {
            std::process::exit(0);
        }
    });
    // SAFETY: a repeating timer on the main run loop.
    let _ = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0 / 30.0, true, &block) };
    ns.run();
}

/// `overlay-launch-NN` / `overlay-return-NN`: (percent, opening).
fn launch_shot(name: &str) -> Option<(f64, bool)> {
    let pc = |p: &str| p.parse().ok();
    name.strip_prefix("overlay-launch-")
        .and_then(pc)
        .map(|p| (p, true))
        .or_else(|| name.strip_prefix("overlay-return-").and_then(pc).map(|p| (p, false)))
}
