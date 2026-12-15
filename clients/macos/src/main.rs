//! freefall-macos: the headless macOS client. Same stack as the menu-bar app,
//! no UI.
//!
//! ```text
//! freefall-macos connect --fake [--brain URL] [--text TEXT] [--mode dry-run|background] [--private NAME] [--seconds N]
//! freefall-macos connect [--brain URL] [--text TEXT] [--mode dry-run|background] [--private APP] [--seconds N] [--fps N] [--no-listen]
//! freefall-macos act [--mode dry-run|background] [--app APP] LINE...   run lines locally (no brain)
//! freefall-macos ax --app APP [--depth N]                              print the app's accessibility tree
//! freefall-macos elements --app APP                                    the element table the client sends
//! freefall-macos grab --out FILE.jpg [--app APP]                       one frame, as the brain would get it
//! freefall-macos doctor                                                permissions and displays
//! freefall-macos overlay-demo                                          (part of the menu-bar app)
//! ```
//!
//! Dry-run is the default everywhere. Drive mode needs the app's consent
//! flow and is refused here. `--fake` (and flags with no command, as the
//! Windows and Linux clients take them) use the core's fake backends.

use std::collections::HashMap;
use std::process::ExitCode;

const USAGE: &str = "usage: freefall-macos <command> [options]
  connect       stream to a brain and execute its commands (--fake: fake backends)
  act           run command lines locally, no brain
  ax            print an app's accessibility tree
  elements      print the element table the client sends
  grab          write one frame (JPEG) as the brain would get it
  doctor        check permissions and displays
  overlay-demo  show the overlay states (the menu-bar app only)";

/// `--name value` options, bare `--flags` and positional arguments.
struct Opts {
    options: HashMap<String, String>,
    flags: Vec<String>,
    positional: Vec<String>,
}

const FLAGS: [&str; 4] = ["fake", "no-listen", "help", "drive-consent"];

fn parse(args: &[String]) -> Opts {
    let mut o = Opts { options: HashMap::new(), flags: Vec::new(), positional: Vec::new() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.strip_prefix("--") {
            Some(name) if FLAGS.contains(&name) => o.flags.push(name.into()),
            Some(name) => {
                if let Some(v) = it.next() {
                    o.options.insert(name.into(), v.clone());
                }
            }
            None => o.positional.push(a.clone()),
        }
    }
    o
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("{msg}");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(sub) = argv.first().cloned() else {
        println!("{USAGE}");
        return ExitCode::from(2);
    };
    // Flags with no command: the shared runner's command line.
    if sub.starts_with("--") && sub != "--help" {
        return connect(&argv);
    }
    let rest = &argv[1..];
    match sub.as_str() {
        "connect" => connect(rest),
        "act" => mac::act(&parse(rest)),
        "ax" => mac::ax(&parse(rest)),
        "elements" => mac::elements(&parse(rest)),
        "grab" => mac::grab(&parse(rest)),
        "doctor" => mac::doctor(),
        "overlay-demo" => fail("the overlay belongs to the menu-bar app; this headless client has no UI"),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            println!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn connect(args: &[String]) -> ExitCode {
    use freefall_client_core::runner;
    let o = parse(args);
    if o.flags.iter().any(|f| f == "fake") {
        // Fake backends: exactly the shared runner (as freefall-windows and freefall-linux).
        let core_args: Vec<String> = args.iter().filter(|a| !matches!(a.as_str(), "--no-listen" | "--drive-consent")).cloned().collect();
        let mut stripped = Vec::new();
        let mut it = core_args.iter();
        while let Some(a) = it.next() {
            if a == "--fps" {
                it.next();
            } else {
                stripped.push(a.clone());
            }
        }
        let a = match runner::parse_args(&stripped) {
            Ok(a) => a,
            Err(e) => return fail(&e),
        };
        let backends = freefall_macos::fake_backends(a.private.as_ref().map(|_| runner::FAKE_TARGET)).backends;
        return match runner::run(freefall_macos::CLIENT_NAME, &a, backends) {
            Ok(lines) => {
                for l in lines {
                    println!("{l}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(1)
            }
        };
    }
    mac::connect_real(&o)
}

#[cfg(not(target_os = "macos"))]
mod mac {
    use super::*;
    pub fn connect_real(_: &Opts) -> ExitCode {
        fail("the real backends need macOS; use --fake")
    }
    pub fn act(_: &Opts) -> ExitCode {
        fail("needs macOS")
    }
    pub fn ax(_: &Opts) -> ExitCode {
        fail("needs macOS")
    }
    pub fn elements(_: &Opts) -> ExitCode {
        fail("needs macOS")
    }
    pub fn grab(_: &Opts) -> ExitCode {
        fail("needs macOS")
    }
    pub fn doctor() -> ExitCode {
        fail("needs macOS")
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::time::{Duration, Instant};

    use freefall_client_core::backend::{Accessibility, Capture, Input};
    use freefall_client_core::lines;
    use freefall_client_core::plan::{self, Mapping};
    use freefall_client_core::privacy::{self, CaptureScope};
    use freefall_client_core::protocol::{DEFAULT_BRAIN_URL, Mode};
    use freefall_client_core::transport::WsTransport;
    use freefall_macos::session::{self, SessionEvent, SessionOptions};
    use freefall_macos::{Target, ax, capture, permissions, resolve_target, sys};

    use super::*;

    fn mode(o: &Opts) -> Result<Mode, String> {
        let m = o.options.get("mode").map(|m| Mode::parse(m).ok_or("mode is dry-run or background")).transpose()?.unwrap_or(Mode::DryRun);
        if m == Mode::Drive {
            return Err("drive mode needs the app's consent flow, which this headless client does not have".into());
        }
        Ok(m)
    }

    fn app(o: &Opts) -> Option<&String> {
        o.options.get("app").or_else(|| o.options.get("private")).or_else(|| o.options.get("target-app"))
    }

    fn target(o: &Opts) -> Result<Option<Target>, String> {
        app(o).map(|q| resolve_target(q)).transpose()
    }

    pub fn connect_real(o: &Opts) -> ExitCode {
        let m = match mode(o) {
            Ok(m) => m,
            Err(e) => return fail(&e),
        };
        let target = match target(o) {
            Ok(t) => t,
            Err(e) => return fail(&e),
        };
        if m == Mode::Background && target.is_none() {
            return fail("background mode needs --private APP");
        }
        let fps: f64 = o.options.get("fps").and_then(|f| f.parse().ok()).filter(|f: &f64| *f > 0.0).unwrap_or(4.0);
        let seconds: u64 = o.options.get("seconds").and_then(|s| s.parse().ok()).unwrap_or(30);
        let opts = SessionOptions {
            brain_url: o.options.get("brain").cloned().unwrap_or_else(|| DEFAULT_BRAIN_URL.into()),
            mode: m,
            scope: target.as_ref().map(Target::scope).unwrap_or_else(freefall_macos::full_screen),
            frame_interval: Duration::from_secs_f64(1.0 / fps),
            listen: !o.flags.iter().any(|f| f == "no-listen"),
            text: o.options.get("text").cloned(),
            ..Default::default()
        };
        let ends_on_task = opts.text.is_some();
        let h = session::start(
            freefall_macos::CLIENT_NAME,
            opts,
            |url| WsTransport::connect(url, Duration::from_secs(5)),
            move || freefall_macos::real_backends(m, target.as_ref()),
        );
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut code = ExitCode::SUCCESS;
        let mut ended = false;
        while Instant::now() < deadline && !ended {
            let Ok(e) = h.events.recv_timeout(Duration::from_millis(200)) else { continue };
            match &e {
                SessionEvent::Started { session, brain } => println!("session {session} with {brain}"),
                SessionEvent::Say(s) => println!("say: {s}"),
                SessionEvent::Label(l) => println!("label: {l}"),
                SessionEvent::Task(t) => {
                    println!("task: {t}");
                    if ends_on_task && matches!(t.as_str(), "done" | "stopped") {
                        ended = true;
                    }
                }
                SessionEvent::Result(r) => println!("{} ok={} {}", r.cmd_id, r.ok, r.error.clone().unwrap_or_default()),
                SessionEvent::Note(n) => eprintln!("note: {n}"),
                SessionEvent::Paused => println!("paused: you took over"),
                SessionEvent::Stopped { released } => println!("stopped by the user; released {released:?}"),
                SessionEvent::Error(err) => {
                    eprintln!("error: {err}");
                    code = ExitCode::from(1);
                }
                SessionEvent::Ended => ended = true,
            }
        }
        h.close();
        code
    }

    /// The mapping for frames of the target's display (or the main display).
    fn mapping(t: Option<&Target>) -> Mapping {
        let d = t.and_then(|t| sys::display(t.display)).unwrap_or_else(sys::main_display);
        let (w, h) = freefall_macos::geometry::frame_size(d.width_pt, d.height_pt, d.scale, freefall_macos::geometry::MAX_EDGE);
        Mapping { region: d.rect(), frame: [w, h] }
    }

    pub fn act(o: &Opts) -> ExitCode {
        if o.positional.is_empty() {
            return fail("act needs at least one command line");
        }
        let m = match mode(o) {
            Ok(m) => m,
            Err(e) => return fail(&e),
        };
        let t = match target(o) {
            Ok(t) => t,
            Err(e) => return fail(&e),
        };
        if m == Mode::Background && t.is_none() {
            return fail("background mode needs --app APP");
        }
        let map = mapping(t.as_ref());
        let mut input = freefall_macos::input::MacInput::new(m, false, t.as_ref().map(|t| t.name.as_str()).unwrap_or(""));
        for l in &o.positional {
            let planned = match lines::parse(l).map_err(|e| e.to_string()).and_then(|line| plan::plan(&line, &map)) {
                Ok(p) => p,
                Err(e) => {
                    println!("{l}: {e}");
                    continue;
                }
            };
            if m == Mode::DryRun {
                let held = freefall_macos::events::HeldState::default();
                match freefall_macos::events::to_os(&planned, &held) {
                    Ok(evs) => println!("{l}: {}", evs.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")),
                    Err(e) => println!("{l}: {e}"),
                }
                continue;
            }
            match input.post(&planned, m, t.as_ref().map(|t| t.binding)) {
                Ok(via) => println!("{l}: ok via {via}"),
                Err(e) => println!("{l}: {e}"),
            }
        }
        ExitCode::SUCCESS
    }

    pub fn ax(o: &Opts) -> ExitCode {
        let t = match target(o) {
            Ok(Some(t)) => t,
            Ok(None) => return fail("ax needs --app"),
            Err(e) => return fail(&e),
        };
        if !permissions::status().accessibility {
            eprintln!("note: Accessibility is not granted; the tree reads empty");
        }
        let depth: usize = o.options.get("depth").and_then(|d| d.parse().ok()).unwrap_or(12);
        let app = ax::AxNode::application(t.binding.pid as i32);
        let (tree, _) = ax::read_tree(&app.all_windows(), ax::MAX_NODES);
        fn dump(n: &freefall_macos::ax_map::AxRaw, d: usize, max: usize) {
            if d > max {
                return;
            }
            let name = [&n.title, &n.description, &n.placeholder, &n.identifier].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
            println!("{}{} {:?} {:?}", "  ".repeat(d), n.role, name, n.frame.map(|f| f.map(|v| v.round() as i64)));
            for c in &n.children {
                dump(c, d + 1, max);
            }
        }
        println!("{} (pid {})", t.name, t.binding.pid);
        for n in &tree {
            dump(n, 1, depth);
        }
        ExitCode::SUCCESS
    }

    pub fn elements(o: &Opts) -> ExitCode {
        let t = match target(o) {
            Ok(Some(t)) => t,
            Ok(None) => return fail("elements needs --app"),
            Err(e) => return fail(&e),
        };
        let map = mapping(Some(&t));
        let mut a = ax::MacAccessibility::new(Mode::DryRun);
        match a.tree(t.binding, map.region, map.frame) {
            Ok(tree) => {
                let (table, truncated) = privacy::element_table(&tree, t.binding, map.frame);
                for e in &table {
                    println!("{}", serde_json::to_string(e).unwrap_or_default());
                }
                if truncated {
                    println!("(truncated)");
                }
                if table.is_empty() && !permissions::status().accessibility {
                    eprintln!("note: Accessibility is not granted; nothing can be read");
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e),
        }
    }

    pub fn grab(o: &Opts) -> ExitCode {
        let Some(out) = o.options.get("out") else { return fail("grab needs --out FILE.jpg") };
        let t = match target(o) {
            Ok(t) => t,
            Err(e) => return fail(&e),
        };
        let scope = t.as_ref().map(Target::scope).unwrap_or_else(freefall_macos::full_screen);
        let mut c = capture::MacCapture::new(t.as_ref().map(|t| t.binding));
        let display = match &scope {
            CaptureScope::FullScreen { display } | CaptureScope::Private { display, .. } => *display,
        };
        let Some(bounds) = c.display_bounds(display) else { return fail("unknown display") };
        let plan = match privacy::plan_capture(&scope, bounds, &c.windows()) {
            Ok(p) => p,
            Err(r) => return fail(&format!("capture refused: {r:?}")),
        };
        match c.grab(display, &plan) {
            Ok(f) => match std::fs::write(out, &f.jpeg) {
                Ok(()) => {
                    println!("{}x{} {} bytes -> {out}", f.width, f.height, f.jpeg.len());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e.to_string()),
            },
            Err(e) => fail(&e),
        }
    }

    pub fn doctor() -> ExitCode {
        let s = permissions::status();
        for l in s.report() {
            println!("{l}");
        }
        for d in sys::displays() {
            println!("display {} {}x{} pt @{}x origin ({}, {})", d.id, d.width_pt, d.height_pt, d.scale, d.x, d.y);
        }
        println!("keyboard layout: read by the app on its main thread");
        if s.missing().is_empty() { ExitCode::SUCCESS } else { ExitCode::from(1) }
    }
}
