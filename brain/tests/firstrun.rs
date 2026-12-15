//! Port of the pure cases in tests/test_firstrun.py (the rest needs the server).

use freefall_brain::commands::{Parsed, parse_all};
use freefall_brain::config::Config;
use freefall_brain::providers::fake::{DEMO_SCRIPT, create};

#[test]
fn demo_script_is_valid_and_harmless() {
    let parsed = parse_all(DEMO_SCRIPT, Some(1280), Some(800), "pixels", None).unwrap();
    assert!(parsed.iter().all(|p| matches!(p, Parsed::Command(_))));
    let verbs: Vec<&str> = parsed.iter().filter_map(|p| p.command()).map(|c| c.verb.as_str()).collect();
    assert_eq!(verbs, ["say", "move", "click", "type", "done"]);
    let cfg = Config::default();
    let p = create("demo", cfg.env.as_ref()).unwrap();
    assert_eq!(p.scripts, vec![DEMO_SCRIPT.to_string()]);
}
