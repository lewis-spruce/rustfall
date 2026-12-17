//! rustfall-browser: the rustfall client on a headless Chromium.
//!
//! ```text
//! rustfall-browser eval [...]          run a task suite end to end (see `eval --help`)
//! rustfall-browser sites               serve the mock sites and print their address
//! rustfall-browser elements URL        print the element table a page gives the brain
//! rustfall-browser shot URL FILE.jpg   save what the brain would see of a page
//! rustfall-browser replay RESULT.json   post an eval task's pixel and key lines again, to debug the harness
//! ```

use std::time::Duration;

use rustfall_browser::backends::{Tab, tree_from};
use rustfall_browser::chrome::Chrome;
use rustfall_browser::{eval, sites};
use rustfall_client_core::privacy::front_rows;

const USAGE: &str = "usage: rustfall-browser eval [--help] | sites | elements URL | shot URL FILE.jpg | replay RESULT.json";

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
            println!("mock sites on {}/ (chat/, calendar/, people/, shop/, board/); Ctrl-C to stop", s.base());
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
        Some("replay") if args.len() == 2 => replay(&args[1]),
        _ => Err(USAGE.into()),
    }
}

/// Post the lines an eval task's brain sent, in order, on a fresh page at
/// the task's start URL (from the shipped suites): input and `open` only,
/// a second apart. Says how each went, so a harness fault shows apart
/// from the model's choices.
fn replay(path: &str) -> Result<i32, String> {
    use rustfall_client_core::lines::{self, Line};
    use rustfall_client_core::plan::{self, Mapping};
    use rustfall_client_core::protocol::Mode;
    use rustfall_client_core::safety::Cancel;

    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let r: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
    let name = r["name"].as_str().ok_or("no task name in the result")?;
    let mut task = None;
    for suite_name in ["default", "hard"] {
        let suite = rustfall_browser::suite::load(&rustfall_browser::suite::named_path(suite_name))?;
        task = task.or_else(|| suite.tasks.into_iter().find(|t| t.name == name));
    }
    let task = task.ok_or(format!("no task {name} in the shipped suites"))?;
    let (_server, chrome) = open_page(&task.start_url)?;
    let tab = Tab::new(chrome);
    let mut b = rustfall_browser::backends::backends(&tab);
    let map = Mapping { region: [0.0, 0.0, 1280.0, 800.0], frame: rustfall_browser::chrome::VIEWPORT };
    for item in r["lines"].as_array().into_iter().flatten() {
        let line_text = item[1].as_str().unwrap_or_default();
        let Ok(line) = lines::parse(line_text) else { continue };
        let started = std::time::Instant::now();
        let outcome = match &line {
            Line::Open { name } => {
                b.open.open(name, None, rustfall_client_core::backend::OpenHow::Background).map(|k| k.as_str())
            }
            l if l.is_element() => continue,
            l => plan::plan_held(l, &map, &b.input.held())
                .and_then(|ev| b.input.post(&ev, Mode::Background, None, &Cancel::never())),
        };
        println!("{:>6} ms  {line_text}  -> {outcome:?}", started.elapsed().as_millis());
        std::thread::sleep(Duration::from_secs(1));
    }
    let (pass, detail) = rustfall_browser::eval::check(&mut tab.borrow_mut(), &task.check);
    println!("check: {} {detail}", if pass { "PASS" } else { "FAIL" });
    Ok(0)
}
