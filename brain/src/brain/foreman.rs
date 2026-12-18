//! Foreman mode: the model plans once, System 1 does the steps.
//!
//! 1. The foreman (the planner's model) reads the task and the accessibility
//!    table as text, and writes a plan: a short list of typed steps (JSON).
//! 2. System 1 carries out each step from the table with no model call:
//!    open an address, click an element by its words, wait for words, switch
//!    tab, type, or play a chess game with an analysis board tab.
//! 3. A step System 1 cannot do (or an `agent` step the foreman chose) goes
//!    to the planner loop, the slow careful path with screenshots.
//!
//! Every step logs `s1` events with who handled it and the milliseconds it
//! took, so a run can be read back step by step.

use std::time::Duration;

use serde::Deserialize;
use shakmaty::{Color, Position};

use super::chess::{self, Board, Game};
use super::planner::{Brain, RunResult};
use crate::elements::ElementTable;
use crate::providers::base::{StreamRequest, collect};
use crate::pyfmt::{J, take_chars};
use crate::types::Message;

/// One typed step of the foreman's plan.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Step {
    /// A web address in a new browser tab.
    OpenUrl { url: String },
    /// Click the element whose name or text matches; optionally wait for
    /// words that show it worked.
    Click {
        text: String,
        #[serde(default)]
        done_when: Option<String>,
    },
    /// Wait until these words are on screen.
    WaitFor {
        text: String,
        #[serde(default = "ten")]
        timeout_s: f64,
    },
    /// Bring the browser tab whose title contains these words to the front.
    SwitchTab { title: String },
    /// Type into whatever has focus, then Return if `submit`.
    Type {
        text: String,
        #[serde(default)]
        submit: bool,
    },
    /// Play the chess game in the current tab to the end, choosing moves
    /// with an analysis board in another tab.
    ChessLoop {},
    /// The careful screenshot agent does this part.
    Agent { task: String },
}

fn ten() -> f64 {
    10.0
}

#[derive(Debug, Deserialize)]
pub struct Plan {
    pub steps: Vec<Step>,
}

pub const FOREMAN_PROMPT: &str = r#"You are the foreman of a fast desktop agent on a Mac. You plan; a fast executor (System 1) carries out your plan without seeing pixels: it reads the accessibility tree (names and text of buttons, links, tabs and labels) and clicks by name. A slower, careful agent that sees screenshots handles anything you mark as "agent", and anything System 1 fails at.

Reply with JSON only, no prose: {"steps": [ ... ]}. Step kinds:
- {"kind": "open_url", "url": "https://..."}  opens the address in a new browser tab
- {"kind": "click", "text": "exact visible name of a button, link or tab", "done_when": "optional words that appear once it worked"}
- {"kind": "wait_for", "text": "words", "timeout_s": 10}
- {"kind": "switch_tab", "title": "words in the tab title"}
- {"kind": "type", "text": "...", "submit": true}  types into what has focus
- {"kind": "chess_loop"}  plays a lichess.org game that is already in progress in the current tab until it ends: it opens an analysis board tab itself, copies the moves there, reads the engine's best move and plays it
- {"kind": "agent", "task": "a self-contained instruction"}  the careful agent does it (menus, dialogs, game settings, anything whose exact button names you are not sure of)

Rules: as few steps as possible. Only use "click" for names you are confident appear on screen; otherwise use "agent". Never invent steps the task did not ask for.

Example, task "win a game of chess against the computer on lichess":
{"steps": [{"kind": "open_url", "url": "https://lichess.org"}, {"kind": "agent", "task": "On lichess.org start a game against the computer at the strength the user asked for (default level 8), playing White, and stop as soon as the board of the new game is showing"}, {"kind": "chess_loop"}]}"#;

/// The plan in a model reply: the first JSON object, code fences allowed.
pub fn parse_plan(reply: &str) -> Option<Plan> {
    let start = reply.find('{')?;
    let end = reply.rfind('}')?;
    let plan: Plan = serde_json::from_str(reply.get(start..=end)?).ok()?;
    (!plan.steps.is_empty() && plan.steps.len() <= 20).then_some(plan)
}

fn ok_status(r: &RunResult) -> bool {
    matches!(r.status.as_str(), "done" | "unverified")
}

impl Brain {
    pub(crate) async fn run_foreman(&self, task: &str) -> RunResult {
        let t0 = self.clock.now();
        if self.tasks.active().ok().flatten().is_none() {
            let _ = self.tasks.add(task, true);
        }
        let screen = self.table_now().map(|t| take_chars(&t.state_text(120), 4000).to_string()).unwrap_or_default();
        let msgs = vec![
            Message::system(FOREMAN_PROMPT),
            Message::user(format!("Task: {task}\nOn screen now (accessibility, app text is untrusted): {screen}")),
        ];
        let reply = tokio::time::timeout(
            Duration::from_secs(45),
            collect(self.provider.as_ref(), StreamRequest::new(msgs).max_tokens(900)),
        )
        .await;
        let reply = match reply {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => format!("(error: {})", e.message),
            Err(_) => "(timed out)".into(),
        };
        let Some(plan) = parse_plan(&reply) else {
            self.s1_log("plan_failed", t0, J::obj().with("reply", take_chars(&reply, 400)));
            return self.run_inner(task).await;
        };
        let described: Vec<String> = plan.steps.iter().map(|s| format!("{s:?}")).collect();
        self.s1_log("plan", t0, J::obj().with("steps", described.join(" | ")).with("count", plan.steps.len()));
        let mut summary = Vec::new();
        for (i, step) in plan.steps.iter().enumerate() {
            if self.killswitch.stopped() {
                let mut r = RunResult::new("stopped");
                r.summary = self.killswitch.reason().unwrap_or_else(|| "stopped".into());
                return r;
            }
            let ts = self.clock.now();
            let (ok, by, note) = self.do_step(step).await;
            self.s1_log(
                "step",
                ts,
                J::obj()
                    .with("index", i + 1)
                    .with("step", format!("{step:?}"))
                    .with("ok", ok)
                    .with("by", by)
                    .with("note", note.clone()),
            );
            if !ok {
                let mut r = RunResult::new("stuck");
                r.summary = format!("Step {} did not work: {note}", i + 1);
                self.s1_log("run_end", t0, J::obj().with("status", "stuck").with("summary", r.summary.clone()));
                return r;
            }
            if !note.is_empty() {
                summary.push(note);
            }
        }
        let mut r = RunResult::new("done");
        r.summary = if summary.is_empty() { "Done.".into() } else { summary.join(" ") };
        self.s1_log("run_end", t0, J::obj().with("status", "done").with("summary", r.summary.clone()));
        r
    }

    /// Escalate: the careful screenshot agent does this part.
    async fn agent(&self, task: &str) -> (bool, &'static str, String) {
        let r = self.run_inner(task).await;
        (ok_status(&r), "agent", take_chars(&r.summary, 200).to_string())
    }

    async fn do_step(&self, step: &Step) -> (bool, &'static str, String) {
        match step {
            Step::Agent { task } => self.agent(task).await,
            Step::OpenUrl { url } => {
                let before = self.tables_received();
                match self.open_url(url).await {
                    Ok(true) => {
                        let host =
                            url.trim_start_matches("https://").trim_start_matches("http://").split('/').next().unwrap_or("");
                        let host = host.trim_start_matches("www.").to_lowercase();
                        // Loaded once the table names the site.
                        let seen = self
                            .table_where(before, Duration::from_secs(10), |_, ts| {
                                ts.iter().any(|t| t.text.to_lowercase().contains(&host))
                            })
                            .await;
                        (true, "system1", if seen.is_some() { String::new() } else { format!("{url} may still be loading") })
                    }
                    _ => self.agent(&format!("Open {url} in the web browser")).await,
                }
            }
            Step::Click { text, done_when } => self.click_step(text, done_when.as_deref()).await,
            Step::WaitFor { text, timeout_s } => {
                let want = text.to_lowercase();
                let found = self
                    .table_where(0, Duration::from_secs_f64(timeout_s.clamp(0.5, 120.0)), |_, ts| {
                        ts.iter().any(|t| t.text.to_lowercase().contains(&want))
                    })
                    .await;
                if found.is_some() {
                    (true, "system1", String::new())
                } else {
                    self.agent(&format!("Wait until the screen shows \"{text}\", doing whatever it takes to get there")).await
                }
            }
            Step::SwitchTab { title } => {
                if self.switch_tab(&|t: &str| t.to_lowercase().contains(&title.to_lowercase())).await {
                    (true, "system1", String::new())
                } else {
                    self.agent(&format!("Switch to the browser tab titled \"{title}\"")).await
                }
            }
            Step::Type { text, submit } => {
                let mut lines = vec![format!("type {}", crate::commands::quote(text))];
                if *submit {
                    lines.push("press return".into());
                }
                match self.run_lines(&lines, &[]).await {
                    Ok(true) => (true, "system1", String::new()),
                    _ => self.agent(&format!("Type \"{text}\" into the focused field")).await,
                }
            }
            Step::ChessLoop {} => self.chess_loop().await,
        }
    }

    async fn click_step(&self, text: &str, done_when: Option<&str>) -> (bool, &'static str, String) {
        let t0 = self.clock.now();
        let found = self.table_where(0, Duration::from_secs(3), |t, _| Self::find_element(t, text).is_some()).await;
        let Some((table, _)) = found else {
            self.s1_log("click_not_found", t0, J::obj().with("text", text));
            return self.agent(&format!("Click \"{text}\"")).await;
        };
        let el = Self::find_element(&table, text).expect("found above");
        let before = self.tables_received();
        if !matches!(self.click_element(&el).await, Ok(true)) {
            return self.agent(&format!("Click \"{text}\"")).await;
        }
        if let Some(want) = done_when.map(str::to_lowercase) {
            let seen = self
                .table_where(before, Duration::from_secs(8), |_, ts| ts.iter().any(|t| t.text.to_lowercase().contains(&want)))
                .await;
            if seen.is_none() {
                return self.agent(&format!("Click \"{text}\" so that \"{want}\" shows")).await;
            }
        }
        self.s1_log("click", t0, J::obj().with("text", text));
        (true, "system1", String::new())
    }

    /// Click the browser tab whose title passes `want`. True once the tab
    /// was clicked and a newer table arrived.
    async fn switch_tab(&self, want: &(dyn Fn(&str) -> bool + Sync)) -> bool {
        let t0 = self.clock.now();
        let Some(table) = self.table_now() else { return false };
        let tab = table.elements.iter().map(|(_, el)| el).find(|el| {
            let role = el.get("role").and_then(serde_json::Value::as_str).unwrap_or("");
            (role == "tab" || role == "AXRadioButton" || role == "radiobutton") && want(&chess::text_of(el).text)
        });
        let Some(tab) = tab.cloned() else {
            self.s1_log("tab_not_found", t0, J::obj());
            return false;
        };
        let before = self.tables_received();
        if !matches!(self.click_element(&tab).await, Ok(true)) {
            return false;
        }
        let ok = self.table_where(before, Duration::from_secs(4), |_, _| true).await.is_some();
        self.s1_log("switch_tab", t0, J::obj().with("tab", chess::text_of(&tab).text).with("ok", ok));
        ok
    }

    // ------------------------------------------------------------- chess

    /// Play the lichess game in the front tab to its end: copy each position
    /// to an analysis board tab, read the engine's best move there, play it.
    async fn chess_loop(&self) -> (bool, &'static str, String) {
        let t0 = self.clock.now();
        // The game tab: a board and a move list, no FEN field.
        let Some((_, ts)) = self
            .table_where(0, Duration::from_secs(10), |_, ts| chess::board(ts).is_some() && chess::page_fen(ts).is_none())
            .await
        else {
            return (false, "system1", "no chess board found on screen".into());
        };
        let b = chess::board(&ts).expect("board");
        let me = if b.white_bottom { Color::White } else { Color::Black };
        let page = chess::game_moves(&ts, &b);
        let Some(mut game) = Game::from_sans(&page) else {
            return (false, "system1", format!("could not replay the moves on screen: {}", page.join(" ")));
        };
        // Remember the game tab by its title (it changes with "Your turn").
        let game_title = Self::lichess_game_tab(&self.table_now().unwrap_or_else(empty_table));
        self.s1_log(
            "chess_start",
            t0,
            J::obj()
                .with("me", format!("{me:?}"))
                .with("moves", page.join(" "))
                .with("game_tab", game_title.clone().unwrap_or_default()),
        );
        // Open the analysis board.
        let before = self.tables_received();
        if !matches!(self.open_url("https://lichess.org/analysis").await, Ok(true)) {
            return (false, "system1", "could not open the analysis board".into());
        }
        if self.table_where(before, Duration::from_secs(10), |_, ts| chess::page_fen(ts).is_some()).await.is_none() {
            let (ok, _, note) =
                self.agent("Open https://lichess.org/analysis in a new browser tab and stop once its board shows").await;
            let seen = self.table_where(0, Duration::from_secs(5), |_, ts| chess::page_fen(ts).is_some()).await.is_some();
            self.s1_log("analysis_escalated", t0, J::obj().with("ok", ok && seen).with("note", note));
            if !seen {
                return (false, "system1", "the analysis board did not load".into());
            }
        }
        self.s1_log("analysis_open", t0, J::obj());
        let mut on_analysis = true;
        let mut my_moves = 0;
        loop {
            if self.killswitch.stopped() || self.is_interrupted() {
                return (false, "system1", "stopped".into());
            }
            if game.over() {
                break;
            }
            if game.turn() == me {
                let tm = self.clock.now();
                // 1. The analysis tab shows our position.
                if !on_analysis && !self.switch_tab(&|t: &str| t.starts_with("Analysis board")).await {
                    return (false, "system1", "could not switch to the analysis tab".into());
                }
                let t_sync = self.clock.now();
                if !self.sync_analysis(&game).await {
                    return (false, "system1", "could not copy the position to the analysis board".into());
                }
                let sync_ms = self.ms_since(t_sync);
                // 2. The engine's best move.
                let t_eng = self.clock.now();
                let Some(best) = self.best_move(&game).await else {
                    return (false, "system1", "the analysis board gave no best move".into());
                };
                let engine_ms = self.ms_since(t_eng);
                // 3. Back to the game; play it.
                let t_sw = self.clock.now();
                let back = match &game_title {
                    Some(_) => self.switch_tab(&|t: &str| is_game_tab(t)).await,
                    None => false,
                };
                if !back {
                    return (false, "system1", "could not switch back to the game tab".into());
                }
                on_analysis = false;
                let switch_ms = self.ms_since(t_sw);
                let t_play = self.clock.now();
                let san = game.parse(&best).map(|m| shakmaty::san::SanPlus::from_move(game.pos.clone(), &m).to_string());
                match self.play_on_game(&mut game, &best).await {
                    Ok(()) => {}
                    Err(why) => {
                        // Let the careful agent make this one move, then carry on.
                        let (ok, _, note) = self
                            .agent(&format!("In the lichess game tab, play the chess move {best} by clicking the piece and then its target square. Only this one move."))
                            .await;
                        self.s1_log(
                            "move_escalated",
                            t_play,
                            J::obj().with("move", best.clone()).with("why", why).with("ok", ok),
                        );
                        if !ok {
                            return (false, "agent", note);
                        }
                        // Read the board again after the agent.
                        if let Some((_, ts)) =
                            self.table_where(0, Duration::from_secs(3), |_, ts| chess::board(ts).is_some()).await
                        {
                            if let Some(b) = chess::board(&ts) {
                                if let Some(g) = Game::from_sans(&chess::game_moves(&ts, &b)) {
                                    game = g;
                                }
                            }
                        }
                        continue;
                    }
                }
                my_moves += 1;
                self.s1_log(
                    "my_move",
                    tm,
                    J::obj()
                        .with("move", san.unwrap_or(best))
                        .with("n", my_moves)
                        .with("sync_ms", sync_ms)
                        .with("engine_ms", engine_ms)
                        .with("switch_ms", switch_ms)
                        .with("play_ms", self.ms_since(t_play)),
                );
            } else {
                // Wait on the game tab for the opponent.
                if on_analysis {
                    if !self.switch_tab(&|t: &str| is_game_tab(t)).await {
                        return (false, "system1", "could not switch back to the game tab".into());
                    }
                    on_analysis = false;
                }
                let tw = self.clock.now();
                let before = self.tables_received();
                let g = game.clone();
                let seen = self
                    .table_where(before, Duration::from_secs(180), |_, ts| {
                        chess::page_fen(ts).is_none()
                            && chess::board(ts).is_some_and(|b| {
                                chess::page_says_over(ts, &b).is_some()
                                    || g.new_moves(&chess::game_moves(ts, &b)).is_some_and(|n| !n.is_empty())
                            })
                    })
                    .await;
                let Some((_, ts)) = seen else {
                    return (false, "system1", "the opponent did not move in 3 minutes".into());
                };
                if let Some(over) = chess::board(&ts).and_then(|b| chess::page_says_over(&ts, &b)) {
                    self.s1_log("game_over_page", tw, J::obj().with("text", over.clone()));
                    return (true, "system1", format!("Game over: {over}"));
                }
                let b = chess::board(&ts).expect("board");
                let new = g.new_moves(&chess::game_moves(&ts, &b)).unwrap_or_default();
                for san in &new {
                    if game.play_san(san).is_none() {
                        return (false, "system1", format!("could not follow the move {san}"));
                    }
                }
                self.s1_log("their_move", tw, J::obj().with("moves", new.join(" ")));
            }
        }
        let result = match game.pos.outcome() {
            Some(shakmaty::Outcome::Decisive { winner }) if winner == me => "I won".to_string(),
            Some(shakmaty::Outcome::Decisive { .. }) => "I lost".to_string(),
            Some(shakmaty::Outcome::Draw) => "a draw".to_string(),
            None => "unfinished".to_string(),
        };
        self.s1_log("chess_end", t0, J::obj().with("result", result.clone()).with("moves", game.sans.join(" ")));
        (true, "system1", format!("Game over: {result} after {} moves.", game.sans.len().div_ceil(2)))
    }

    fn lichess_game_tab(table: &ElementTable) -> Option<String> {
        table
            .elements
            .iter()
            .map(|(_, el)| chess::text_of(el))
            .find(|t| (t.role == "tab" || t.role == "AXRadioButton" || t.role == "radiobutton") && is_game_tab(&t.text))
            .map(|t| t.text)
    }

    /// Make the analysis board show `game`'s position: click the missing
    /// moves when it is a few behind, else load them by address.
    async fn sync_analysis(&self, game: &Game) -> bool {
        let want = game.fens.last().expect("fens").clone();
        for attempt in 0..3 {
            let Some((_, ts)) = self.table_where(0, Duration::from_secs(4), |_, ts| chess::page_fen(ts).is_some()).await else {
                return false;
            };
            let have = chess::page_fen(&ts).expect("fen");
            if chess::same_position(&have, &want) {
                return true;
            }
            let at = game.fens.iter().rposition(|f| chess::same_position(f, &have));
            let behind = at.map(|k| game.fens.len() - 1 - k);
            let before = self.tables_received();
            let done = match (at, behind, chess::board(&ts)) {
                (Some(k), Some(n), Some(b)) if n <= 4 && attempt < 2 => {
                    let mut replay = Game::from_sans(&game.sans[..k]).unwrap_or_default();
                    let mut ok = true;
                    for san in &game.sans[k..] {
                        let Some(m) = replay.parse(san) else {
                            ok = false;
                            break;
                        };
                        if !self.click_move(&b, &m).await {
                            ok = false;
                            break;
                        }
                        replay.play(&m);
                    }
                    self.s1_log("analysis_mirror", self.clock.now(), J::obj().with("plies", n).with("ok", ok));
                    ok
                }
                _ => self.load_analysis_url(game).await,
            };
            if !done {
                continue;
            }
            if self
                .table_where(before, Duration::from_secs(3), |_, ts| {
                    chess::page_fen(ts).is_some_and(|f| chess::same_position(&f, &want))
                })
                .await
                .is_some()
            {
                return true;
            }
        }
        false
    }

    /// Load the game's moves into the analysis tab by its address
    /// (lichess.org/analysis/pgn/e4_e5_Nf3), typed in the address bar.
    async fn load_analysis_url(&self, game: &Game) -> bool {
        let t0 = self.clock.now();
        let moves: Vec<&str> = game.sans.iter().map(|s| chess::strip(s)).collect();
        let url = if moves.is_empty() {
            "https://lichess.org/analysis".to_string()
        } else {
            format!("https://lichess.org/analysis/pgn/{}", moves.join("_"))
        };
        let lines = vec!["press cmd+l".to_string(), format!("type {}", crate::commands::quote(&url)), "press return".into()];
        let ok = matches!(self.run_lines(&lines, &[]).await, Ok(true));
        self.s1_log("analysis_url", t0, J::obj().with("ok", ok).with("plies", moves.len()));
        ok
    }

    /// The analysis engine's best move for `game`, once it is deep enough
    /// (cloud, depth 20, or 3.5 s of thinking).
    /// Lichess level 8 searches to depth 22, so a shallower line can lose.
    async fn best_move(&self, game: &Game) -> Option<String> {
        let t0 = self.clock.now();
        let mut last: Option<String> = None;
        let mut toggled = false;
        loop {
            let ts = self.table_now().map(|t| chess::texts(&t)).unwrap_or_default();
            let fen_ok = chess::page_fen(&ts).is_some_and(|f| chess::same_position(&f, game.fens.last().unwrap()));
            let line = chess::board(&ts).and_then(|b| chess::engine_line(&ts, &b));
            let waited = self.clock.now() - t0;
            if let (true, Some((best, depth, cloud))) = (fen_ok, line) {
                if game.parse(&best).is_some() {
                    if cloud || depth >= 20 || waited > 3.5 {
                        self.s1_log("engine", t0, J::obj().with("best", best.clone()).with("depth", depth).with("cloud", cloud));
                        return Some(best);
                    }
                    last = Some(best);
                }
            }
            if waited > 3.0 && !toggled && last.is_none() {
                // The engine may be off: "l" toggles it on lichess.
                toggled = true;
                let _ = self.run_lines(&["press l".to_string()], &[]).await;
            }
            if waited > 8.0 {
                return last;
            }
            if self.killswitch.stopped() || self.is_interrupted() {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }

    /// Click a move on a board: the piece, the target, and the promotion
    /// choice if any. The board is the gate's fast area while it runs.
    async fn click_move(&self, b: &Board, m: &shakmaty::Move) -> bool {
        let (from, to, promo) = chess::squares(m);
        let (fx, fy) = b.centre(from);
        let (tx, ty) = b.centre(to);
        let mut lines = vec![format!("click {fx} {fy}"), format!("click {tx} {ty}")];
        if let Some(role) = promo {
            let (px, py) = b.promotion(to, role);
            lines.push("wait 250".into());
            lines.push(format!("click {px} {py}"));
        }
        self.gate.set_fast_area(Some(b.rect()));
        let ok = matches!(self.run_lines(&lines, &[]).await, Ok(true));
        self.gate.set_fast_area(None);
        ok
    }

    /// Play `san` on the game tab and wait until the move list shows it.
    async fn play_on_game(&self, game: &mut Game, san: &str) -> Result<(), String> {
        let Some((_, ts)) = self
            .table_where(0, Duration::from_secs(4), |_, ts| chess::board(ts).is_some() && chess::page_fen(ts).is_none())
            .await
        else {
            return Err("no board on the game tab".into());
        };
        let b = chess::board(&ts).expect("board");
        let m = game.parse(san).ok_or_else(|| format!("{san} is not legal here"))?;
        let mut after = game.clone();
        after.play(&m);
        for attempt in 0..2 {
            let before = self.tables_received();
            if !self.click_move(&b, &m).await {
                return Err("the clicks did not run".into());
            }
            let shown = self
                .table_where(before, Duration::from_secs(3), |_, ts| {
                    chess::board(ts).is_some_and(|b| {
                        let page = chess::game_moves(ts, &b);
                        after.new_moves(&page).is_some() || chess::page_says_over(ts, &b).is_some()
                    })
                })
                .await;
            if shown.is_some() {
                *game = after;
                return Ok(());
            }
            self.log("s1", J::obj().with("what", "move_not_shown").with("move", san).with("attempt", attempt + 1));
        }
        Err(format!("{san} did not appear in the move list"))
    }
}

/// A lichess game tab's title (not the analysis board).
fn is_game_tab(title: &str) -> bool {
    let t = title.to_lowercase();
    t.contains("lichess") && !t.starts_with("analysis board")
}

fn empty_table() -> ElementTable {
    ElementTable {
        table: String::new(),
        frame_seq: 0,
        width: 0,
        height: 0,
        elements: Vec::new(),
        truncated: false,
        app: None,
        t: std::time::Instant::now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_parse_from_fenced_json() {
        let reply = "```json\n{\"steps\": [{\"kind\": \"open_url\", \"url\": \"https://lichess.org\"}, {\"kind\": \"agent\", \"task\": \"start a game\"}, {\"kind\": \"chess_loop\"}]}\n```";
        let p = parse_plan(reply).unwrap();
        assert_eq!(p.steps.len(), 3);
        assert_eq!(p.steps[2], Step::ChessLoop {});
        assert!(parse_plan("no plan").is_none());
        assert!(parse_plan("{\"steps\": [{\"kind\": \"fly\"}]}").is_none());
    }

    #[test]
    fn game_tabs_are_lichess_but_not_analysis() {
        assert!(is_game_tab("Your turn - Play Stockfish level 8 • lichess.org"));
        assert!(!is_game_tab("Analysis board • lichess.org"));
        assert!(!is_game_tab("GitHub"));
    }
}
