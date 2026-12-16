//! What the planner does with a model's imperfect reply: prose, glued lines,
//! the same wait twice. Offline: a scripted provider.

mod common_brain;

use common_brain::{Opts, make};
use rustfall_brain::brain::{BrainConfig, prompt};

fn opts() -> Opts {
    Opts {
        cfg: BrainConfig { max_turns: 3, verify_done: false, early_done_threshold: None, ..BrainConfig::default() },
        ..Opts::default()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn glued_lines_run_as_separate_commands() {
    let h = make(&["click 10 10wait 50click 20 20\ndone \"ok\"\n"], opts());
    let result = h.brain.run("t").await;
    let cmds: Vec<&str> = result.timings.iter().map(|t| t.command.as_str()).collect();
    assert_eq!(cmds, ["click 10 10", "wait 50", "click 20 20", "done \"ok\""], "{result:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_same_wait_twice_in_a_row_runs_once() {
    let h = make(&["click 10 10\nwait 50\nwait 50\nclick 20 20\nwait 50\ndone \"ok\"\n"], opts());
    let result = h.brain.run("t").await;
    let cmds: Vec<&str> = result.timings.iter().map(|t| t.command.as_str()).collect();
    assert_eq!(cmds, ["click 10 10", "wait 50", "click 20 20", "wait 50", "done \"ok\""], "{result:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_prose_reply_is_told_to_write_commands_and_the_next_turn_acts() {
    let h = make(&["We need issue command.\n", "click 10 10\ndone \"ok\"\n"], opts());
    let result = h.brain.run("t").await;
    assert_eq!(result.status, "done", "{result:?}");
    assert!(h.context(1).contains("no valid command lines"), "{}", h.context(1));
    assert_eq!(h.clicks(), 1);
}

#[test]
fn the_prompt_opens_with_commands_only() {
    for p in [prompt::mac_prompt(), prompt::mac_prompt_shown(), prompt::windows_prompt()] {
        let first = p.lines().next().unwrap();
        assert!(first.contains("whole reply is command lines and nothing else"), "{first}");
        assert!(p.contains("no thinking out loud"));
        assert!(p.contains("do not write them again"));
    }
}
