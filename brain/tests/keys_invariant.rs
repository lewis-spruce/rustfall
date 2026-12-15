//! Invariant: API keys come only from the environment and are never written
//! to disk. A full dry run (fake model, run log, task store) under temp dirs
//! must leave the key in no file, and the public config never carries it.

mod common_safety;

use std::path::Path;
use std::sync::Arc;

use common_safety::tmp_dir;
use rustfall_brain::act::executor::{DryRunBackend, Executor};
use rustfall_brain::brain::{Brain, BrainConfig};
use rustfall_brain::capture::gate::encode_jpeg;
use rustfall_brain::capture::ring::FrameRing;
use rustfall_brain::clock::SessionClock;
use rustfall_brain::config::{Config, Overrides, load_config_env};
use rustfall_brain::env::MapEnv;
use rustfall_brain::providers::fake::{DEMO_SCRIPT, FakeProvider};
use rustfall_brain::safety::gate::SafetyGate;
use rustfall_brain::tasks::TaskStore;
use rustfall_brain::telemetry::Telemetry;
use rustfall_brain::types::Frame;
use image::RgbImage;

const OPENAI_KEY: &str = "sk-proj-invariant-SYNTHETIC-0123456789abcdef";
const CUSTOM_KEY: &str = "custom-shape-free-SYNTHETIC-key-42";

fn files_containing(dir: &Path, needle: &[u8], hits: &mut Vec<String>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            files_containing(&p, needle, hits);
        } else if let Ok(bytes) = std::fs::read(&p) {
            if bytes.windows(needle.len()).any(|w| w == needle) {
                hits.push(p.display().to_string());
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn api_keys_are_read_from_env_and_never_written_to_disk() {
    let root = tmp_dir("keys");
    let (runs, data) = (root.join("runs"), root.join("data"));
    // A config file may name the variable that holds a key, never the key.
    let toml = root.join("config.toml");
    std::fs::write(&toml, "[keys]\nanthropic = \"MY_CLAUDE\"\n").unwrap();
    let env = MapEnv::new(&[("OPENAI_API_KEY", OPENAI_KEY), ("MY_CLAUDE", CUSTOM_KEY)]).arc();
    let cfg: Config = load_config_env(Some(&toml), &Overrides::default(), env, None).unwrap();
    assert_eq!(cfg.api_key("openai").as_deref(), Some(OPENAI_KEY));
    assert_eq!(cfg.api_key("anthropic").as_deref(), Some(CUSTOM_KEY));
    let public = cfg.public_dict().dumps();
    assert!(!public.contains(OPENAI_KEY) && !public.contains(CUSTOM_KEY), "{public}");
    assert!(public.contains("MY_CLAUDE")); // the variable name, not its value

    let clock = SessionClock::new();
    let tele = Arc::new(Telemetry::new(&runs, clock, None, true).unwrap());
    tele.event("session", rustfall_brain::pyfmt::J::obj().with("config", cfg.public_dict()));
    let tasks = Arc::new(TaskStore::open(data.join("tasks.sqlite"), &tele.session_id).unwrap());

    let ring = Arc::new(FrameRing::new(4));
    ring.push(Frame::new(encode_jpeg(&RgbImage::new(1280, 800), 70).unwrap(), 1280, 800, 0.0));
    let provider = Arc::new(FakeProvider::new("demo", Some(vec![DEMO_SCRIPT.to_string()])));
    let executor = Arc::new(Executor::new(Box::new(DryRunBackend::new()), clock, None, false));
    let mut brain =
        Brain::new(provider, None, ring, executor, Arc::new(SafetyGate::new(None)), clock, BrainConfig::default()).unwrap();
    brain.telemetry = Some(tele.clone());
    brain.tasks = tasks.clone();
    brain.print = Arc::new(|_: &str| {});
    let result = brain.run("show me a dry run").await;
    assert_eq!(result.status, "done", "{result:?}");
    tele.close();
    drop(brain);
    drop(tasks);

    for key in [OPENAI_KEY, CUSTOM_KEY] {
        let mut hits = vec![];
        files_containing(&root, key.as_bytes(), &mut hits);
        assert!(hits.is_empty(), "{key} written to {hits:?}");
    }
    // The run did write its log and task store there.
    assert!(std::fs::read_dir(&runs).unwrap().count() == 1 && data.join("tasks.sqlite").is_file());
}
