//! `freefall-app`: the Freefall menu-bar app.
//!
//!   freefall-app                 normal launch
//!   freefall-app --demo          in-memory settings and history, a throwaway
//!                                Keychain service, the Demo model, Dry-run
//!   freefall-app --shot NAME [--theme light|dark] [--frame-file PATH]
//!                                render one window with sample data and exit

#[cfg(target_os = "macos")]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1).cloned());
    if let Some(name) = opt("--shot") {
        freefall_app::ui::shots::run(&name, opt("--theme").as_deref(), opt("--frame-file"));
        return;
    }
    freefall_app::ui::app::run(freefall_app::ui::app::Launch { demo: args.iter().any(|a| a == "--demo") });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("freefall-app runs on macOS only");
}
