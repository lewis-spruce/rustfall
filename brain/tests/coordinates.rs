//! Port of tests/test_coordinates.py: Gemini points on a 0-1000 grid.

use std::sync::{Arc, Mutex};

use freefall_brain::act::executor::{DryRunBackend, Executor};
use freefall_brain::brain::{Brain, BrainConfig, RunResult, system_prompt};
use freefall_brain::capture::ring::FrameRing;
use freefall_brain::clock::SessionClock;
use freefall_brain::commands::{
    Args, Command, LineOpts, LineParser, NORM1000, PIXELS, Parsed, coordinate_space, parse_all, parse_line,
};
use freefall_brain::config::Config;
use freefall_brain::decide::fake::FakeDecider;
use freefall_brain::env::MapEnv;
use freefall_brain::providers::base::Provider;
use freefall_brain::providers::fake::FakeProvider;
use freefall_brain::providers::get_provider;
use freefall_brain::safety::gate::SafetyGate;
use freefall_brain::safety::killswitch::KillSwitch;
use freefall_brain::types::Frame;

fn one_in(text: &str, w: i64, h: i64, space: &str) -> Command {
    let mut out = parse_all(text, Some(w), Some(h), space, None).unwrap();
    assert_eq!(out.len(), 1);
    match out.remove(0) {
        Parsed::Command(c) => c,
        other => panic!("{other:?}"),
    }
}

fn one(text: &str, w: i64, h: i64) -> Command {
    one_in(text, w, h, NORM1000)
}

fn xy(c: &Command) -> (i64, i64) {
    match c.args {
        Args::Click { x, y, .. } | Args::Xy { x, y } => (x, y),
        _ => panic!("{c:?}"),
    }
}

#[test]
fn grid_points_land_on_the_fixture_in_the_app_crop() {
    let field = one("click 414 384 left\n", 872, 576);
    assert_eq!(xy(&field), (361, 221));
    assert_eq!(field.raw, "click 361 221 left");
    assert_eq!(field.source.as_deref(), Some("click 414 384 left"));
    let button = one("click 858 384 left\n", 872, 576);
    assert_eq!(xy(&button), (748, 221));
}

#[test]
fn grid_points_land_on_the_fixture_in_the_full_frame() {
    let field = one("click 809 786 left\n", 1280, 831);
    assert_eq!(xy(&field), (1035, 653));
    assert_eq!(field.raw, "click 1035 653 left");
}

#[test]
fn pixels_space_is_unchanged() {
    let p = one_in("click 414 384 left\n", 872, 576, PIXELS);
    assert_eq!(xy(&p), (414, 384));
    assert!(p.source.is_none() && p.as_written() == p.raw);
}

#[test]
fn grid_bounds_and_edges() {
    assert_eq!(xy(&one("click 1000 1000\n", 872, 576)), (871, 575));
    assert_eq!(xy(&one("move 0 0\n", 872, 576)), (0, 0));
    let out = parse_all("click 1200 5\n", Some(1280), Some(831), NORM1000, None).unwrap();
    assert!(matches!(out.as_slice(), [Parsed::Rejected(_)]));
}

#[test]
fn drag_inspect_and_scroll_conversion() {
    let d = one("drag 0 500 1000 500\n", 872, 576);
    assert_eq!(d.args, Args::Line { x1: 0, y1: 288, x2: 871, y2: 288 });
    assert_eq!(d.raw, "drag 0 288 871 288");
    let i = one("inspect 500 500 100 50\n", 872, 576);
    assert_eq!(i.args, Args::Rect { x: 436, y: 288, w: 87, h: 29 });
    let s = one("scroll 500 500 0 300\n", 872, 576);
    assert_eq!(s.args, Args::Scroll { x: 436, y: 288, dx: 0, dy: 300 });
    assert_eq!(one("click 500 500 right x2\n", 872, 576).raw, "click 436 288 right x2");
}

#[test]
fn non_pointer_lines_pass_through() {
    let t = one("type \"Jev\"\n", 872, 576);
    assert!(t.raw == "type \"Jev\"" && t.source.is_none());
}

#[test]
fn unknown_space_is_refused() {
    assert!(LineParser::new(Some(10), Some(10), "percent", None).is_err());
}

#[test]
fn grid_without_frame_size_is_refused() {
    for (w, h) in [(None, Some(576)), (Some(872), None), (None, None), (Some(0), Some(576)), (Some(872), Some(0))] {
        let e = LineParser::new(w, h, NORM1000, None).err().expect("refused");
        assert!(e.message.contains("width and height"), "{}", e.message);
        let e = parse_all("click 414 384\n", w, h, NORM1000, None).err().expect("refused");
        assert!(e.message.contains("width and height"), "{}", e.message);
    }
}

#[test]
fn pixels_without_frame_size_still_parse() {
    let out = parse_all("click 414 384\n", None, None, PIXELS, None).unwrap();
    assert!(matches!(&out[..], [Parsed::Command(c)] if xy(c).0 == 414));
}

#[test]
fn provider_conventions() {
    let cfg = Config::with_env(MapEnv::new(&[]).arc());
    let space = |spec: &str| {
        let p = get_provider(spec, &cfg).unwrap_or_else(|e| panic!("{spec}: {}", e.message));
        coordinate_space(p.coordinate_space(), None).unwrap()
    };
    assert_eq!(space("gemini:gemini-3.1-flash-lite"), NORM1000);
    assert_eq!(space("openrouter:google/gemini-3.1-flash-lite"), NORM1000);
    assert_eq!(space("openrouter:anthropic/claude-haiku-5-5"), PIXELS);
    assert_eq!(space("ollama:qwen2.5vl"), PIXELS);
    // gemini-computer-use (PIXELS in Python) is not ported to this build.
    assert_eq!(coordinate_space(FakeProvider::new("", None).coordinate_space(), None).unwrap(), PIXELS);
    let gem = get_provider("openrouter:google/gemini-3.1-flash-lite", &cfg).unwrap();
    assert_eq!(coordinate_space(gem.coordinate_space(), Some("pixels")).unwrap(), PIXELS);
    assert_eq!(coordinate_space(gem.coordinate_space(), Some("auto")).unwrap(), NORM1000);
    assert!(coordinate_space(gem.coordinate_space(), Some("percent")).is_err());
}

#[test]
fn prompt_names_the_grid_only_for_grid_models() {
    assert!(system_prompt(NORM1000, false, false, false).contains("0-1000 grid"));
    assert!(system_prompt(PIXELS, false, false, false).contains("pixels in the attached screenshot"));
    assert!(!system_prompt(PIXELS, false, false, false).contains("0-1000 grid"));
}

#[cfg(target_os = "macos")]
#[test]
fn prompt_uses_menus_by_keyboard_and_its_keys_parse() {
    for space in [PIXELS, NORM1000] {
        assert!(system_prompt(space, false, false, false).contains("never by clicking the menu bar"));
    }
    for line in ["press cmd+shift+/", "press cmd+,", "press down", "press return"] {
        assert!(matches!(parse_line(line, LineOpts::default()), Some(Parsed::Command(_))), "{line}");
    }
}

fn run_brain(w: u32, h: u32, scripts: Vec<String>) -> (Arc<FakeProvider>, RunResult) {
    let clock = SessionClock::new();
    let ring = Arc::new(FrameRing::new(8));
    ring.push(Frame::new(b"\xff\xd8jpeg".to_vec(), w, h, clock.now()));
    let mut provider = FakeProvider::new("", Some(scripts));
    provider.chunk = 5;
    provider.space = NORM1000.into(); // a grid model
    let provider = Arc::new(provider);
    let decider = Arc::new(FakeDecider::with(&[("risk", serde_json::json!(0)), ("step_done", serde_json::json!(0.9))]));
    let ks = Arc::new(KillSwitch::default());
    let executor = Arc::new(Executor::new(Box::new(DryRunBackend::new()), clock, Some(ks.clone()), false));
    let cfg = BrainConfig { max_turns: 2, ..BrainConfig::default() };
    let mut brain =
        Brain::new(provider.clone(), Some(decider.clone()), ring, executor, Arc::new(SafetyGate::new(Some(decider))), clock, cfg)
            .unwrap();
    brain.killswitch = ks;
    let printed = Arc::new(Mutex::new(Vec::<String>::new()));
    let p2 = printed.clone();
    brain.print = Arc::new(move |m: &str| p2.lock().unwrap().push(m.to_string()));
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let result = rt.block_on(brain.run("search for Jev"));
    (provider, result)
}

#[test]
fn brain_executes_grid_lines_in_frame_pixels() {
    for (w, h, line, expected) in [
        (872, 576, "click 414 384 left", "click 361 221 left"),
        (1280, 831, "click 809 786 left", "click 1035 653 left"),
    ] {
        let (provider, result) = run_brain(w, h, vec![format!("{line}\n"), "done \"ok\"\n".into()]);
        assert_eq!(result.timings[0].command, expected);
        let calls = provider.calls();
        let ctx2 = &calls[1].messages[1].content;
        assert!(ctx2.contains(&format!("{line} (ok, simulated)")) && !ctx2.contains(expected), "{ctx2}");
        assert!(calls[0].messages[0].content.contains("0-1000 grid"));
    }
}
