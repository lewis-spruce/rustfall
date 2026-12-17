//! rustfall-browser: the rustfall client on a headless Chromium.
//!
//! ```text
//! rustfall-browser eval [...]          run a task suite end to end (see `eval --help`)
//! rustfall-browser sites               serve the mock sites and print their address
//! rustfall-browser elements URL        print the element table a page gives the brain
//! rustfall-browser shot URL FILE.jpg   save what the brain would see of a page
//! ```

use std::time::Duration;

use rustfall_browser::backends::{Tab, tree_from};
use rustfall_browser::chrome::Chrome;
use rustfall_browser::{eval, sites};
use rustfall_client_core::privacy::front_rows;

const USAGE: &str = "usage: rustfall-browser eval [--help] | sites | elements URL | shot URL FILE.jpg";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e}");
            2
        }
    };
    std::process::exit(code);
}

/// A site path (`/chat/`) is served by the mock server for the call.
fn open_page(url: &str) -> Result<(Option<sites::Server>, Chrome), String> {
    let server = if url.starts_with('/') { Some(sites::Server::start(sites::default_root())?) } else { None };
    let full = match &server {
        Some(s) => format!("{}{url}", s.base()),
        None => url.to_string(),
    };
    let mut chrome = Chrome::launch()?;
    chrome.navigate(&full, Duration::from_secs(20))?;
    std::thread::sleep(Duration::from_millis(300));
    Ok((server, chrome))
}

fn run(args: &[String]) -> Result<i32, String> {
    match args.first().map(String::as_str) {
        Some("eval") => eval::run(&eval::parse_args(&args[1..])?),
        Some("sites") => {
            let s = sites::Server::start(sites::default_root())?;
            println!("mock sites on {}/ (chat/, calendar/, people/, shop/); Ctrl-C to stop", s.base());
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        Some("elements") if args.len() == 2 => {
            let (_server, chrome) = open_page(&args[1])?;
            let tab = Tab::new(chrome);
            let mut t = tab.borrow_mut();
            let binding = t.binding;
            let page = t.chrome.cdp.eval(include_str!("ax.js"))?;
            let (rows, truncated) = front_rows(&tree_from(&page, binding), binding, rustfall_browser::chrome::VIEWPORT);
            for (e, _) in rows {
                println!("{}", serde_json::to_string(&e).unwrap_or_default());
            }
            if truncated {
                println!("(truncated)");
            }
            Ok(0)
        }
        Some("shot") if args.len() == 3 => {
            let (_server, mut chrome) = open_page(&args[1])?;
            let jpeg = chrome.cdp.screenshot_jpeg(85)?;
            std::fs::write(&args[2], &jpeg).map_err(|e| e.to_string())?;
            println!("{} ({:?})", args[2], rustfall_browser::chrome::jpeg_size(&jpeg));
            Ok(0)
        }
        _ => Err(USAGE.into()),
    }
}
