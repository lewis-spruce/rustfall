//! rustfall-macos: the headless macOS client. Same stack as the menu-bar app,
//! no UI.
//!
//! ```text
//! rustfall-macos connect --fake [--brain URL] [--text TEXT] [--mode dry-run|background|guide] [--private NAME] [--seconds N]
//! rustfall-macos connect [--brain URL] [--text TEXT] [--mode dry-run|background|guide] [--private APP] [--seconds N] [--fps N] [--no-listen]
//! rustfall-macos act [--mode dry-run|background] [--app APP] LINE...   run lines locally (no brain)
//! rustfall-macos ax --app APP [--depth N]                              print the app's accessibility tree
//! rustfall-macos elements --app APP                                    the element table the client sends
//! rustfall-macos grab --out FILE.jpg [--app APP]                       one frame, as the brain would get it
//! rustfall-macos doctor                                                permissions and displays
//! rustfall-macos overlay-demo                                          (part of the menu-bar app)
//! ```
//!
//! Dry-run is the default everywhere. Drive mode needs the app's consent
//! flow and is refused here. `--fake` (and flags with no command, as the
//! Windows and Linux clients take them) use the core's fake backends and
//! never start the input tap. Both run the same session as the app.

use std::collections::HashMap;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use rustfall_client_core::backend::Backends;
use rustfall_client_core::privacy::CaptureScope;
use rustfall_client_core::protocol::{DEFAULT_BRAIN_URL, Mode};
use rustfall_client_core::runner::FAKE_TARGET;
use rustfall_client_core::transport::WsTransport;
use rustfall_macos::session::{self, SessionEvent, SessionOptions};

const USAGE: &str = "usage: rustfall-macos <command> [options]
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
    let mut o = Opts {
        options: HashMap::new(),
        flags: Vec::new(),
        positional: Vec::new(),
    };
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
        "overlay-demo" => {
            fail("the overlay belongs to the menu-bar app; this headless client has no UI")
        }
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

fn mode(o: &Opts) -> Result<Mode, String> {
    let m = o
        .options
        .get("mode")
        .map(|m| Mode::parse(m).ok_or("mode is dry-run, background or guide"))
        .transpose()?
        .unwrap_or(Mode::DryRun);
    if m == Mode::Drive {
        return Err(
            "drive mode needs the app's consent flow, which this headless client does not have"
                .into(),
        );
    }
    Ok(m)
}

fn app(o: &Opts) -> Option<&String> {
    o.options
        .get("app")
        .or_else(|| o.options.get("private"))
        .or_else(|| o.options.get("target-app"))
}

fn connect(args: &[String]) -> ExitCode {
    let o = parse(args);
    let m = match mode(&o) {
        Ok(m) => m,
        Err(e) => return fail(&e),
    };
    if o.flags.iter().any(|f| f == "fake") {
        // The fake app instance on the fake display; no tap, nothing touched.
        let scope = match app(&o) {
            Some(name) => CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: name.clone(),
            },
            None => CaptureScope::FullScreen { display: 1 },
        };
        let target = scope.binding();
        let opts = SessionOptions {
            listen: false,
            ..options(&o, m, scope)
        };
        return connect_with(&o, opts, move || Ok(rustfall_macos::fake_backends(target)));
    }
    mac::connect_real(&o, m)
}

/// The options both connects share; `scope` is already resolved.
fn options(o: &Opts, m: Mode, scope: CaptureScope) -> SessionOptions {
    let fps: f64 = o
        .options
        .get("fps")
        .and_then(|f| f.parse().ok())
        .filter(|f: &f64| *f > 0.0)
        .unwrap_or(4.0);
    SessionOptions {
        brain_url: o
            .options
            .get("brain")
            .cloned()
            .unwrap_or_else(|| DEFAULT_BRAIN_URL.into()),
        mode: m,
        scope,
        frame_interval: Duration::from_secs_f64(1.0 / fps),
        listen: !o.flags.iter().any(|f| f == "no-listen"),
        text: o.options.get("text").cloned(),
        ..Default::default()
    }
}

/// Run one session and print what happens until the task ends or time is up.
fn connect_with(
    o: &Opts,
    opts: SessionOptions,
    build: impl FnOnce() -> Result<Backends, String> + Send + 'static,
) -> ExitCode {
    if opts.mode == Mode::Background && opts.scope.binding().is_none() {
        return fail("background mode needs --private APP");
    }
    let seconds: u64 = o
        .options
        .get("seconds")
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let ends_on_task = opts.text.is_some();
    let h = session::start(
        rustfall_macos::CLIENT_NAME,
        opts,
        |url| WsTransport::connect(url, Duration::from_secs(5)),
        build,
    );
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut code = ExitCode::SUCCESS;
    let mut ended = false;
    while Instant::now() < deadline && !ended {
        let Ok(e) = h.events.recv_timeout(Duration::from_millis(200)) else {
            continue;
        };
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
            SessionEvent::Result(r) => println!(
                "{} ok={} {}",
                r.cmd_id,
                r.ok,
                r.error.clone().unwrap_or_default()
            ),
            SessionEvent::Note(n) => eprintln!("note: {n}"),
            SessionEvent::Paused => println!("paused: you took over"),
            SessionEvent::Stopped { released } => {
                println!("stopped by the user; released {released:?}")
            }
            SessionEvent::Confirm(r) => println!("confirm (denied, no UI): {}", r.summary),
            SessionEvent::Show(_) => {}
            SessionEvent::Error(err) => {
                eprintln!("error: {err}");
                code = ExitCode::from(1);
            }
            SessionEvent::Ended => ended = true,
        }
    }
    if ends_on_task && !ended {
        println!("timed out before the task ended");
    }
    h.close();
    code
}

#[cfg(not(target_os = "macos"))]
mod mac {
    use super::*;
    pub fn connect_real(_: &Opts, _: Mode) -> ExitCode {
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

    use rustfall_client_core::backend::{Accessibility, Capture, Input};
    use rustfall_client_core::lines;
    use rustfall_client_core::plan::{self, Mapping};
    use rustfall_client_core::privacy;
    use rustfall_client_core::safety::Cancel;
    use rustfall_macos::{Target, ax, capture, permissions, resolve_target, sys};

    use super::*;

    fn target(o: &Opts) -> Result<Option<Target>, String> {
        app(o).map(|q| resolve_target(q)).transpose()
    }

    pub fn connect_real(o: &Opts, m: Mode) -> ExitCode {
        let target = match target(o) {
            Ok(t) => t,
            Err(e) => return fail(&e),
        };
        let scope = target
            .as_ref()
            .map(Target::scope)
            .unwrap_or_else(rustfall_macos::full_screen);
        connect_with(o, options(o, m, scope), move || {
            rustfall_macos::real_backends(m, target.as_ref())
        })
    }

    /// The mapping for frames of the target's display (or the main display).
    fn mapping(t: Option<&Target>) -> Mapping {
        let d = t
            .and_then(|t| sys::display(t.display))
            .unwrap_or_else(sys::main_display);
        let (w, h) = rustfall_macos::geometry::frame_size(
            d.width_pt,
            d.height_pt,
            d.scale,
            rustfall_macos::geometry::MAX_EDGE,
        );
        Mapping {
            region: d.rect(),
            frame: [w, h],
        }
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
        let mut input = rustfall_macos::input::MacInput::new(
            m,
            false,
            t.as_ref().map(|t| t.name.as_str()).unwrap_or(""),
        );
        for l in &o.positional {
            let planned = match lines::parse(l)
                .map_err(|e| e.to_string())
                .and_then(|line| plan::plan(&line, &map))
            {
                Ok(p) => p,
                Err(e) => {
                    println!("{l}: {e}");
                    continue;
                }
            };
            if m == Mode::DryRun {
                let held = rustfall_macos::events::HeldState::default();
                match rustfall_macos::events::to_os(&planned, &held) {
                    Ok(evs) => println!(
                        "{l}: {}",
                        evs.iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Err(e) => println!("{l}: {e}"),
                }
                continue;
            }
            match input.post(&planned, m, t.as_ref().map(|t| t.binding), &Cancel::never()) {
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
        let depth: usize = o
            .options
            .get("depth")
            .and_then(|d| d.parse().ok())
            .unwrap_or(12);
        let app = ax::AxNode::application(t.binding.pid as i32);
        let (tree, _) = ax::read_tree(&app.all_windows(), ax::MAX_NODES);
        fn dump(n: &rustfall_macos::ax_map::AxRaw, d: usize, max: usize) {
            if d > max {
                return;
            }
            let name = [&n.title, &n.description, &n.placeholder, &n.identifier]
                .into_iter()
                .find(|s| !s.is_empty())
                .cloned()
                .unwrap_or_default();
            println!(
                "{}{} {:?} {:?}",
                "  ".repeat(d),
                n.role,
                name,
                n.frame.map(|f| f.map(|v| v.round() as i64))
            );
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
        let Some(out) = o.options.get("out") else {
            return fail("grab needs --out FILE.jpg");
        };
        let t = match target(o) {
            Ok(t) => t,
            Err(e) => return fail(&e),
        };
        let scope = t
            .as_ref()
            .map(Target::scope)
            .unwrap_or_else(rustfall_macos::full_screen);
        let mut c = capture::MacCapture::new(t.as_ref().map(|t| t.binding));
        let display = match &scope {
            CaptureScope::FullScreen { display } | CaptureScope::Private { display, .. } => {
                *display
            }
        };
        let Some(bounds) = c.display_bounds(display) else {
            return fail("unknown display");
        };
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
            println!(
                "display {} {}x{} pt @{}x origin ({}, {})",
                d.id, d.width_pt, d.height_pt, d.scale, d.x, d.y
            );
        }
        println!("keyboard layout: read by the app on its main thread");
        if s.missing().is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        }
    }
}
