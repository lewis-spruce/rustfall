//! Whole-screen sessions (no target app): element tables for the frontmost
//! app. They give the safety gate the name under a pixel click and the focus
//! it needs before Return or Space, so an unattended run is not stopped by a
//! confirmation nobody answers.

mod server_support;

use serde_json::{Value, json};

use server_support::*;

const FRONT: &str = "ax.elements.frontmost";

fn field() -> Value {
    json!({"n": 1, "role": "AXTextField", "placeholder": "Search", "x": 4, "y": 10, "w": 80, "h": 16})
}
fn delete_btn() -> Value {
    json!({"n": 2, "role": "AXButton", "title": "Delete", "x": 4, "y": 60, "w": 30, "h": 16})
}
fn secure() -> Value {
    json!({"n": 3, "role": "AXTextField", "subrole": "AXSecureTextField", "placeholder": "Value", "x": 4, "y": 34, "w": 80, "h": 16})
}
fn table(app: &str, els: &[Value]) -> Value {
    json!({"table": "t1", "frame_seq": 17, "frame": [W, H], "app": app, "elements": els})
}

/// A whole-screen client: no target app, advertising the capability.
async fn screen_client(script: &str, caps: &[&str]) -> (Client, std::sync::Arc<rustfall_brain::server::Session>) {
    // Not a `fake:` provider spec, so the session acts for real (the executor is
    // the client's, here a test): the gate asks outside dry-run.
    let create = create("background", json!({"capabilities": caps}));
    client(config("openrouter:test/planner", "fake", "fake:search"), with_provider(fake(&[script, "done \"ok\""])), create).await
}

/// Run the task; answer every command, approve every confirmation. Returns
/// how many confirmations the gate asked for.
async fn confirms(ws: &mut Client, text: &str) -> usize {
    ws.send("input.text.append", json!({"text": text})).await;
    let mut asked = 0;
    loop {
        let e = ws.next().await;
        let d = e["data"].clone();
        match e["type"].as_str().unwrap() {
            "confirm.request" => {
                asked += 1;
                ws.send("confirm.reply", json!({"confirm_id": d["confirm_id"], "approved": true})).await;
            }
            "computer.commands" => {
                for c in d["cmds"].as_array().unwrap() {
                    ws.ack(c, true, None).await;
                }
            }
            "task.updated" if d["state"] == "done" => return asked,
            _ => {}
        }
    }
}

async fn with_table(script: &str, tbl: Value, state: Option<Value>) -> usize {
    let (mut ws, s) = screen_client(script, &["ax.query", "ax.elements", FRONT]).await;
    if let Some(state) = state {
        ws.send("client.state", state).await;
    }
    ws.send("ax.elements", tbl).await;
    for _ in 0..200 {
        if s.elements.latest().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    confirms(&mut ws, "search for cats").await
}

const SEARCH: &str = "click 44 18\ntype \"cats\"\npress return\n";
const DELETE: &str = "click 19 68\n";

#[test]
fn return_after_a_pixel_click_on_a_search_field_does_not_ask() {
    run(async {
        assert_eq!(with_table(SEARCH, table("Notes", &[field(), delete_btn()]), None).await, 0);
    });
}

#[test]
fn without_a_table_return_asks() {
    run(async {
        let (mut ws, _s) = screen_client(SEARCH, &["ax.query"]).await;
        assert_eq!(confirms(&mut ws, "search for cats").await, 1);
    });
}

#[test]
fn a_pixel_click_on_delete_still_asks() {
    run(async {
        assert_eq!(with_table(DELETE, table("Notes", &[field(), delete_btn()]), None).await, 1);
    });
}

#[test]
fn a_pixel_click_on_a_secure_field_then_typing_asks() {
    run(async {
        let tbl = table("Notes", &[field(), secure()]);
        assert_eq!(with_table("click 44 42\ntype \"cats\"\n", tbl, None).await, 1);
    });
}

#[test]
fn a_table_for_another_app_than_the_frontmost_is_not_used() {
    run(async {
        let state = json!({"held": [], "pointer": {"x": 1, "y": 1}, "frontmost_app": "Mail"});
        assert_eq!(with_table(SEARCH, table("Notes", &[field()]), Some(state)).await, 1);
        let state = json!({"held": [], "pointer": {"x": 1, "y": 1}, "frontmost_app": "Notes"});
        assert_eq!(with_table(SEARCH, table("Notes", &[field()]), Some(state)).await, 0);
    });
}

#[test]
fn a_table_without_an_app_is_not_used_in_a_whole_screen_session() {
    run(async {
        let mut tbl = table("Notes", &[field()]);
        tbl.as_object_mut().unwrap().remove("app");
        let (mut ws, s) = screen_client(SEARCH, &["ax.elements", FRONT]).await;
        ws.send("ax.elements", tbl).await;
        ws.until("error", json!({})).await;
        assert!(s.elements.latest().is_none());
    });
}

#[test]
fn tables_need_the_capability_in_a_whole_screen_session() {
    run(async {
        let (mut ws, s) = screen_client(SEARCH, &["ax.query", "ax.elements"]).await;
        ws.send("ax.elements", table("Notes", &[field()])).await;
        ws.until("error", json!({})).await;
        assert!(s.elements.latest().is_none());
    });
}

#[test]
fn a_table_older_than_the_frame_is_not_used() {
    run(async {
        let mut tbl = table("Notes", &[field()]);
        tbl["frame_seq"] = json!(3);
        assert_eq!(with_table(SEARCH, tbl, None).await, 1);
    });
}

#[test]
fn a_clients_normalized_role_reads_through_its_platform_role() {
    run(async {
        // What the macOS client sends: role "field", the AX role beside it.
        let plain = json!({"n": 1, "role": "field", "ax_role": "AXTextField", "placeholder": "Search", "x": 4, "y": 10, "w": 80, "h": 16});
        assert_eq!(with_table(SEARCH, table("Notes", &[plain]), None).await, 0);
        // A text area is not a plain field: Return may send.
        let area = json!({"n": 1, "role": "field", "ax_role": "AXTextArea", "placeholder": "Message", "x": 4, "y": 10, "w": 80, "h": 16});
        assert_eq!(with_table(SEARCH, table("Notes", &[area]), None).await, 1);
        // The marker a whole-screen client adds to a password field.
        let pw = json!({"n": 1, "role": "field", "ax_role": "AXTextField", "subrole": "AXSecureTextField", "placeholder": "Value", "x": 4, "y": 10, "w": 80, "h": 16});
        assert_eq!(with_table("click 44 18\ntype \"x\"\n", table("Notes", &[pw]), None).await, 1);
    });
}
