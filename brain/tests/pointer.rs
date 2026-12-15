//! The Brain-loop part of tests/test_pointer.py, with a scripted pointer.

mod common_brain;

use std::sync::{Arc, Mutex};

use common_brain::{Opts, make};
use freefall_brain::brain::BrainConfig;
use freefall_brain::capture::gate::encode_jpeg;
use freefall_brain::capture::ring::FrameSource;
use freefall_brain::commands::{LineOpts, Parsed, parse_line};
use freefall_brain::point::{PointDispatch, PointResult, Pointer};
use freefall_brain::types::Frame;
use futures_util::future::BoxFuture;
use image::{Rgb, RgbImage};

const W: u32 = 400;
const H: u32 = 300;

/// The target app's window in frame px; black elsewhere.
fn masked_jpeg() -> Vec<u8> {
    let mut im = RgbImage::new(W, H);
    for y in 80..220 {
        for x in 100..300 {
            im.put_pixel(x, y, Rgb([200, 200, 200]));
        }
    }
    encode_jpeg(&im, 90).unwrap()
}

struct ScriptedPointer {
    lines: Vec<String>,
    status: String,
    calls: Mutex<Vec<(String, bool)>>,
}

impl ScriptedPointer {
    fn new(lines: &[&str]) -> Arc<Self> {
        Arc::new(ScriptedPointer {
            lines: lines.iter().map(|s| s.to_string()).collect(),
            status: "done".into(),
            calls: Mutex::new(vec![]),
        })
    }
}

impl Pointer for ScriptedPointer {
    fn name(&self) -> String {
        "scripted".into()
    }
    fn point<'a>(
        &'a self,
        instruction: &'a str,
        _frames: Arc<dyn FrameSource>,
        dispatch: &'a mut dyn PointDispatch,
        _should_stop: &'a (dyn Fn() -> bool + Send + Sync),
        stop_after_press: bool,
    ) -> BoxFuture<'a, PointResult> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((instruction.to_string(), stop_after_press));
            for line in &self.lines {
                if !dispatch.dispatch(line.clone()).await {
                    return PointResult { detail: "denied".into(), lines: self.lines.clone(), ..PointResult::new("stopped") };
                }
            }
            PointResult { lines: self.lines.clone(), ..PointResult::new(&self.status) }
        })
    }
}

fn brain_with(pointer: Option<Arc<ScriptedPointer>>, scripts: &[&str]) -> common_brain::Harness {
    make(
        scripts,
        Opts {
            chunk: 7,
            frame: Frame::new(masked_jpeg(), W, H, 0.0),
            cfg: BrainConfig { max_turns: 2, ..BrainConfig::default() },
            pointer: pointer.map(|p| p as Arc<dyn Pointer>),
            ..Opts::default()
        },
    )
}

#[test]
fn point_line_grammar() {
    let p = parse_line("point \"Click the \\\"Apply\\\" button\"", LineOpts::default()).unwrap();
    let c = p.command().unwrap();
    assert!(c.verb == "point" && c.text() == Some("Click the \"Apply\" button"));
    assert!(matches!(parse_line("point \"\"", LineOpts::default()), Some(Parsed::Rejected(_))));
    let long = format!("point \"{}\"", "x".repeat(201));
    assert!(matches!(parse_line(&long, LineOpts::default()), Some(Parsed::Rejected(_))));
    assert!(parse_line("Point the mouse at the button", LineOpts::default()).is_none()); // prose
}

#[tokio::test(flavor = "current_thread")]
async fn planner_point_line_runs_pointer_lines_through_the_gate() {
    let pointer = ScriptedPointer::new(&["move 150 100", "click 200 150"]);
    let h = brain_with(Some(pointer.clone()), &["point \"Click the Search button\"\ndone \"ok\"\n"]);
    let result = h.brain.run("search").await;
    assert_eq!(result.status, "done");
    // dry-run: stop after the press
    assert_eq!(*pointer.calls.lock().unwrap(), vec![("Click the Search button".to_string(), true)]);
    let gated: Vec<&str> = result.timings.iter().map(|t| t.command.as_str()).collect();
    assert_eq!(&gated[..2], &["move 150 100  [point 1]", "click 200 150  [point 2]"]);
    assert!(result.timings.iter().all(|t| matches!(t.extra_str("verdict"), Some("allow" | "confirm"))));
    assert_eq!(&h.kinds()[..4], &["mouse_move", "mouse_move", "mouse_down", "mouse_up"]);
    assert!(h.system(0).contains("Pointer lane (available"));
}

#[tokio::test(flavor = "current_thread")]
async fn point_without_a_pointer_feeds_back_and_runs_nothing() {
    let h = brain_with(None, &["point \"Click OK\"\n", "done \"ok\"\n"]);
    h.brain.run("t").await;
    assert!(h.posted().is_empty());
    assert!(h.context(1).contains("point is unavailable"));
    assert!(!h.system(0).contains("Pointer lane"));
}

#[tokio::test(flavor = "current_thread")]
async fn pointer_lines_cannot_nest_a_point() {
    let pointer = ScriptedPointer::new(&["point \"again\""]);
    let h = brain_with(Some(pointer.clone()), &["point \"Click OK\"\ndone \"ok\"\n"]);
    h.brain.run("t").await;
    assert!(h.posted().is_empty() && pointer.calls.lock().unwrap().len() == 1);
}
