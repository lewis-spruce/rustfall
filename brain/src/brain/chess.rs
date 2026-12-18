//! System 1's chess reading: everything it needs from a chess web page's
//! accessibility table, as plain text and positions, with no model and no
//! pixels. Pure, so it is tested on recorded tables.
//!
//! - [`Board`]: square centres from the a-h and 1-8 coordinate labels
//!   (lichess draws them inside the corner of each edge square), either way up.
//! - [`game_moves`]: the move list beside the board, in order.
//! - [`page_fen`]: the analysis board's FEN field.
//! - [`engine_line`]: the analysis engine's best line and depth.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use shakmaty::fen::Fen;
use shakmaty::san::{San, SanPlus};
use shakmaty::uci::UciMove;
use shakmaty::{CastlingMode, Chess, Color, EnPassantMode, Move, Position, Role, Square};

use crate::commands::{Element, element_name};
use crate::elements::ElementTable;

/// One table entry as System 1 reads it: its text and centre in frame pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Text {
    pub text: String,
    pub cx: f64,
    pub cy: f64,
    pub role: String,
}

fn num(el: &Element, k: &str) -> f64 {
    el.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

/// Every element's name and value (each its own entry when both are set),
/// with its centre.
pub fn texts(table: &ElementTable) -> Vec<Text> {
    let mut out = Vec::new();
    for (_, el) in &table.elements {
        let t = text_of(el);
        let value = el.get("value").and_then(Value::as_str).unwrap_or("").trim();
        if !value.is_empty() && value != t.text {
            out.push(Text { text: value.to_string(), ..t.clone() });
        }
        if !t.text.is_empty() {
            out.push(t);
        }
    }
    out
}

pub fn text_of(el: &Element) -> Text {
    let name = element_name(el);
    let text = if name.trim().is_empty() {
        el.get("value").and_then(Value::as_str).unwrap_or("").trim().to_string()
    } else {
        name.trim().to_string()
    };
    let role = el.get("role").and_then(Value::as_str).unwrap_or("").to_string();
    Text { text, cx: num(el, "x") + num(el, "w") / 2.0, cy: num(el, "y") + num(el, "h") / 2.0, role }
}

static SAN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:O-O(?:-O)?|[KQRBN][a-h]?[1-8]?x?[a-h][1-8]|[a-h](?:x[a-h])?[1-8](?:=?[QRBN])?)[+#]?$").unwrap()
});
static MOVE_NO_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+\.(?:\.\.)?$").unwrap());
static DEPTH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Depth (\d+)").unwrap());

pub fn is_san(s: &str) -> bool {
    SAN_RE.is_match(s)
}

/// Square centres in frame pixels, read from the coordinate labels.
#[derive(Debug, Clone, PartialEq)]
pub struct Board {
    /// Centre x of files a..h.
    pub cols: [f64; 8],
    /// Centre y of ranks 1..8.
    pub rows: [f64; 8],
    /// Square size.
    pub s: f64,
    /// White is at the bottom (so the player is White).
    pub white_bottom: bool,
}

impl Board {
    pub fn centre(&self, sq: Square) -> (i64, i64) {
        (self.cols[sq.file() as usize].round() as i64, self.rows[sq.rank() as usize].round() as i64)
    }

    /// `[x, y, w, h]` of the whole board.
    pub fn rect(&self) -> [i64; 4] {
        let min_x = self.cols.iter().cloned().fold(f64::MAX, f64::min) - self.s / 2.0;
        let min_y = self.rows.iter().cloned().fold(f64::MAX, f64::min) - self.s / 2.0;
        [min_x.round() as i64, min_y.round() as i64, (self.s * 8.0).round() as i64, (self.s * 8.0).round() as i64]
    }

    pub fn right(&self) -> f64 {
        let [x, _, w, _] = self.rect();
        (x + w) as f64
    }

    pub fn bottom(&self) -> f64 {
        let [_, y, _, h] = self.rect();
        (y + h) as f64
    }

    pub fn top(&self) -> f64 {
        self.rect()[1] as f64
    }

    /// Where a promotion piece is picked: lichess stacks queen, knight,
    /// rook, bishop from the target square towards the board's middle.
    pub fn promotion(&self, to: Square, role: Role) -> (i64, i64) {
        let k = match role {
            Role::Knight => 1.0,
            Role::Rook => 2.0,
            Role::Bishop => 3.0,
            _ => 0.0,
        };
        let (x, y) = self.centre(to);
        let towards_middle = if (y as f64) < (self.top() + self.s * 4.0) { 1.0 } else { -1.0 };
        (x, (y as f64 + towards_middle * k * self.s).round() as i64)
    }
}

/// Labels on one line (files: the same `cy`; ranks: the same `cx`, within a
/// few pixels), fitted as `coord = a + slope * index`. The line with the
/// most labels whose spacing fits `want` (when given) wins; two are enough,
/// so labels cut off the end of a long table do not matter.
fn label_fit(ts: &[Text], names: &[&str; 8], files: bool, want: Option<f64>) -> Option<(f64, f64, f64)> {
    let cands: Vec<&Text> = ts.iter().filter(|t| names.contains(&t.text.as_str())).collect();
    let mut best: Option<(usize, (f64, f64, f64))> = None;
    for anchor in &cands {
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for t in cands.iter().filter(|t| if files { (t.cy - anchor.cy).abs() < 4.0 } else { (t.cx - anchor.cx).abs() < 4.0 }) {
            let i = names.iter().position(|n| *n == t.text).unwrap() as f64;
            if !pts.iter().any(|(j, _)| *j == i) {
                pts.push((i, if files { t.cx } else { t.cy }));
            }
        }
        if pts.len() < 2 {
            continue;
        }
        let mut slopes: Vec<f64> = Vec::new();
        for (k, (i, v)) in pts.iter().enumerate() {
            for (j, w) in &pts[k + 1..] {
                slopes.push((w - v) / (j - i));
            }
        }
        let slope = median(&mut slopes);
        let a = median(&mut pts.iter().map(|(i, v)| v - slope * i).collect::<Vec<_>>());
        let fits = slope.abs() > 10.0
            && pts.iter().all(|(i, v)| (v - (a + slope * i)).abs() < slope.abs() * 0.15)
            && want.is_none_or(|s| (slope.abs() - s).abs() < s * 0.15);
        if fits && best.as_ref().is_none_or(|(n, _)| pts.len() > *n) {
            best = Some((pts.len(), (a, slope, if files { anchor.cy } else { anchor.cx })));
        }
    }
    best.map(|(_, f)| f)
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// The board from its coordinate labels. Labels inside the squares sit in
/// the corner (files near the left of their square, ranks near its top);
/// labels outside the board sit on the square centres.
pub fn board(ts: &[Text]) -> Option<Board> {
    let (af, sf, _) = label_fit(ts, &["a", "b", "c", "d", "e", "f", "g", "h"], true, None)?;
    let s = sf.abs();
    let (ar, sr, rank_x) = label_fit(ts, &["1", "2", "3", "4", "5", "6", "7", "8"], false, Some(s))?;
    let white_bottom = sf > 0.0;
    // White at the bottom: rank 1 is lowest, so y falls as the rank rises.
    if white_bottom != (sr < 0.0) {
        return None;
    }
    let max_file_x = af.max(af + 7.0 * sf);
    let inside = rank_x - max_file_x > 0.75 * s;
    let off = if inside { s / 2.0 - 3.0 } else { 0.0 };
    let cols = std::array::from_fn(|i| af + sf * i as f64 + off);
    let rows = std::array::from_fn(|r| ar + sr * r as f64 + off);
    Some(Board { cols, rows, s, white_bottom })
}

/// The moves of the game in the list beside the board, in order.
pub fn game_moves(ts: &[Text], b: &Board) -> Vec<String> {
    let mut ms: Vec<&Text> =
        ts.iter().filter(|t| t.cx > b.right() && t.cy > b.top() - 4.0 && t.cy < b.bottom() && is_san(&t.text)).collect();
    ms.sort_by(|a, b| {
        let row = |t: &Text| (t.cy / 5.0).round() as i64;
        row(a).cmp(&row(b)).then(a.cx.partial_cmp(&b.cx).unwrap())
    });
    ms.into_iter().map(|t| t.text.clone()).collect()
}

/// The analysis board's position, from its FEN field.
pub fn page_fen(ts: &[Text]) -> Option<String> {
    ts.iter().map(|t| t.text.as_str()).find(|t| t.matches('/').count() == 7 && t.parse::<Fen>().is_ok()).map(str::to_string)
}

/// The engine's best line beside the board: its first move (SAN) and the
/// depth shown ("CLOUD" counts as deep).
pub fn engine_line(ts: &[Text], b: &Board) -> Option<(String, u32, bool)> {
    let side = |t: &&Text| t.cx > b.right() && t.cy < b.bottom();
    let first_no =
        ts.iter().filter(side).filter(|t| MOVE_NO_RE.is_match(&t.text)).min_by(|a, b| a.cy.partial_cmp(&b.cy).unwrap())?;
    let best = ts
        .iter()
        .filter(side)
        .filter(|t| (t.cy - first_no.cy).abs() < 5.0 && t.cx > first_no.cx && is_san(&t.text))
        .min_by(|a, b| a.cx.partial_cmp(&b.cx).unwrap())?;
    let depth = ts.iter().filter(side).find_map(|t| DEPTH_RE.captures(&t.text).and_then(|c| c[1].parse().ok())).unwrap_or(0);
    let cloud = ts.iter().filter(side).any(|t| t.text == "CLOUD");
    Some((best.text.clone(), depth, cloud))
}

/// Game over, as the panel beside the board says it.
pub fn page_says_over(ts: &[Text], b: &Board) -> Option<String> {
    const OVER: &[&str] = &["Checkmate", "is victorious", "Stalemate", "Draw", "Game aborted", "resigned", "Time out"];
    ts.iter()
        .filter(|t| t.cx > b.right() && t.cy > b.top() - 4.0 && t.cy < b.bottom())
        .find(|t| OVER.iter().any(|w| t.text.contains(w)))
        .map(|t| t.text.clone())
}

/// A game replayed from SAN, with each position's FEN for matching the
/// analysis board.
#[derive(Debug, Clone)]
pub struct Game {
    pub pos: Chess,
    pub sans: Vec<String>,
    pub fens: Vec<String>,
}

pub fn strip(san: &str) -> &str {
    san.trim_end_matches(['+', '#'])
}

pub fn fen_of(pos: &Chess) -> String {
    Fen::from_position(pos.clone(), EnPassantMode::Legal).to_string()
}

/// Placement and side to move: what two boards must agree on.
pub fn same_position(a: &str, b: &str) -> bool {
    let key = |f: &str| f.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
    key(a) == key(b)
}

impl Default for Game {
    fn default() -> Self {
        let pos = Chess::default();
        Game { fens: vec![fen_of(&pos)], pos, sans: Vec::new() }
    }
}

impl Game {
    pub fn from_sans(sans: &[String]) -> Option<Game> {
        let mut g = Game::default();
        for s in sans {
            g.play_san(s)?;
        }
        Some(g)
    }

    pub fn parse(&self, san: &str) -> Option<Move> {
        San::from_ascii(strip(san).as_bytes()).ok()?.to_move(&self.pos).ok()
    }

    pub fn play_san(&mut self, san: &str) -> Option<Move> {
        let m = self.parse(san)?;
        self.play(&m);
        Some(m)
    }

    pub fn play(&mut self, m: &Move) {
        let san = SanPlus::from_move(self.pos.clone(), m).to_string();
        self.pos = self.pos.clone().play(m).expect("legal move");
        self.sans.push(san);
        self.fens.push(fen_of(&self.pos));
    }

    /// Moves the page shows beyond ours, if the page agrees with ours on the
    /// latest moves (the start of a long list may be cut off).
    pub fn new_moves(&self, page: &[String]) -> Option<Vec<String>> {
        let ours: Vec<&str> = self.sans.iter().map(|s| strip(s)).collect();
        let theirs: Vec<&str> = page.iter().map(|s| strip(s)).collect();
        if theirs.len() >= ours.len() && theirs[..ours.len()] == ours[..] {
            return Some(page[ours.len()..].to_vec());
        }
        // A cut-off list: find where our last few moves end in theirs. Four
        // in a row anywhere, or fewer when the list starts part-way through them.
        let most = ours.len().min(4);
        for k in (2..=most).rev() {
            let tail = &ours[ours.len() - k..];
            for end in (k..=theirs.len()).rev() {
                if theirs[end - k..end] == *tail && (k == most || end == k) {
                    return Some(page[end..].to_vec());
                }
            }
        }
        None
    }

    pub fn turn(&self) -> Color {
        self.pos.turn()
    }

    pub fn over(&self) -> bool {
        self.pos.is_game_over()
    }
}

/// From and to squares as a player clicks them (castling: king to its target).
pub fn squares(m: &Move) -> (Square, Square, Option<Role>) {
    match m.to_uci(CastlingMode::Standard) {
        UciMove::Normal { from, to, promotion } => (from, to, promotion),
        _ => unreachable!("standard chess moves are normal UCI moves"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str, cx: f64, cy: f64) -> Text {
        Text { text: text.into(), cx, cy, role: "AXStaticText".into() }
    }

    /// The lichess game page as Zen's table gave it (White at the bottom),
    /// with the move list after 1. e4 e5 2. Nf3 Nc6.
    fn game_page() -> Vec<Text> {
        let mut v = vec![t("PLAY", 402.0, 34.0), t("Stockfish level 8", 1020.0, 260.0), t("Your turn", 986.0, 387.0)];
        for (i, f) in ["a", "b", "c", "d", "e", "f", "g", "h"].iter().enumerate() {
            v.push(t(f, 443.0 + 65.43 * i as f64, 572.0));
        }
        for (i, r) in ["8", "7", "6", "5", "4", "3", "2", "1"].iter().enumerate() {
            v.push(t(r, 960.0, 57.0 + 65.43 * i as f64));
        }
        v.extend([
            t("e4", 1014.0, 294.0),
            t("e5", 1097.0, 294.0),
            t("1", 987.0, 294.0),
            t("Nf3", 1016.0, 307.0),
            t("Nc6", 1100.0, 307.0),
            t("2", 987.0, 307.0),
        ]);
        v
    }

    #[test]
    fn board_centres_match_clicks_that_played_nf3() {
        let b = board(&game_page()).unwrap();
        assert!(b.white_bottom);
        // Recorded clicks that played 2. Nf3: g1 at (865, 545), f3 at (800, 414).
        let (gx, gy) = b.centre(Square::G1);
        let (fx, fy) = b.centre(Square::F3);
        assert!((gx - 865).abs() <= 3 && (gy - 545).abs() <= 3, "{gx},{gy}");
        assert!((fx - 800).abs() <= 3 && (fy - 414).abs() <= 3, "{fx},{fy}");
    }

    #[test]
    fn a_flipped_board_mirrors_the_squares() {
        let mut v = Vec::new();
        for (i, f) in ["h", "g", "f", "e", "d", "c", "b", "a"].iter().enumerate() {
            v.push(t(f, 443.0 + 65.43 * i as f64, 572.0));
        }
        for (i, r) in ["1", "2", "3", "4", "5", "6", "7", "8"].iter().enumerate() {
            v.push(t(r, 960.0, 57.0 + 65.43 * i as f64));
        }
        let b = board(&v).unwrap();
        assert!(!b.white_bottom);
        let (hx, h1y) = b.centre(Square::H1);
        assert!((hx - 473).abs() <= 3 && (h1y - 87).abs() <= 3, "{hx},{h1y}");
    }

    #[test]
    fn the_move_list_reads_in_order_and_replays() {
        let page = game_page();
        let b = board(&page).unwrap();
        let ms = game_moves(&page, &b);
        assert_eq!(ms, ["e4", "e5", "Nf3", "Nc6"]);
        let g = Game::from_sans(&ms).unwrap();
        assert_eq!(g.turn(), Color::White);
        assert!(same_position(&g.fens[4], "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3"));
    }

    #[test]
    fn new_moves_survive_a_cut_off_list() {
        let g = Game::from_sans(&["e4".into(), "e5".into(), "Nf3".into(), "Nc6".into(), "Bb5".into()]).unwrap();
        let full: Vec<String> = ["e4", "e5", "Nf3", "Nc6", "Bb5", "a6"].map(String::from).to_vec();
        assert_eq!(g.new_moves(&full).unwrap(), ["a6"]);
        let cut: Vec<String> = ["Nf3", "Nc6", "Bb5", "a6"].map(String::from).to_vec();
        assert_eq!(g.new_moves(&cut).unwrap(), ["a6"]);
        assert_eq!(g.new_moves(&full[..5]).unwrap(), Vec::<String>::new());
        assert!(g.new_moves(&["d4".to_string()]).is_none());
    }

    #[test]
    fn the_engine_line_and_fen_read_from_the_analysis_page() {
        // Zen's table of lichess.org/analysis after 1. e4 e5 2. Nf3 Nc6.
        let mut v = game_page();
        v.retain(|x| !["e4", "e5", "Nf3", "Nc6", "1", "2", "Your turn"].contains(&x.text.as_str()) || x.cx < 960.0);
        for (i, r) in ["8", "7", "6", "5", "4", "3", "2", "1"].iter().enumerate() {
            v.push(t(r, 960.0, 57.0 + 65.43 * i as f64));
        }
        v.extend([
            t("+0.2", 1020.0, 63.0),
            t("Depth 65", 1064.0, 67.0),
            t("CLOUD", 1089.0, 67.0),
            t("3.", 979.0, 81.0),
            t("Bb5", 990.0, 81.0),
            t("Nf6", 1004.0, 81.0),
            t("4.", 1014.0, 81.0),
            t("O-O", 1025.0, 81.0),
            t("e4", 1008.0, 95.0),
            t("1", 987.0, 95.0),
            t("3. Bb5", 280.0, 304.0),
            t("r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3", 711.0, 598.0),
        ]);
        let b = board(&v).unwrap();
        assert_eq!(engine_line(&v, &b), Some(("Bb5".into(), 65, true)));
        assert!(page_fen(&v).unwrap().starts_with("r1bqkbnr/"));
    }

    /// A real Zen table of lichess.org/analysis after 1. e4 e5 2. Nf3 Nc6,
    /// cut at 150 elements (so the "h" label is missing), browser tabs and
    /// sidebar removed.
    #[test]
    fn a_recorded_analysis_table_gives_board_fen_and_best_move() {
        let els: Vec<Value> = include_str!("../../tests/golden/lichess_analysis_table.jsonl")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let table = crate::elements::parse_table(
            &serde_json::json!({"table": "t1", "frame_seq": 1, "frame": [1280, 800], "elements": els}),
        )
        .unwrap();
        let ts = texts(&table);
        let b = board(&ts).expect("board from 7 file labels and 8 ranks");
        assert!(b.white_bottom);
        let (gx, gy) = b.centre(Square::G1);
        assert!((gx - 865).abs() <= 3 && (gy - 545).abs() <= 3, "{gx},{gy}");
        assert!(same_position(&page_fen(&ts).unwrap(), "r1bqkbnr/pppp1ppp/2n5/4p3/4P3/5N2/PPPP1PPP/RNBQKB1R w KQkq - 2 3"));
        let (best, depth, cloud) = engine_line(&ts, &b).unwrap();
        assert_eq!((best.as_str(), depth, cloud), ("Bb5", 65, true));
        assert!(page_says_over(&ts, &b).is_none());
    }

    #[test]
    fn castling_and_promotion_click_squares() {
        let g = Game::from_sans(&["e4", "e5", "Nf3", "Nc6", "Bc4", "Bc5"].map(String::from)).unwrap();
        let (from, to, _) = squares(&g.parse("O-O").unwrap());
        assert_eq!((from, to), (Square::E1, Square::G1));
        let g = Game {
            pos: "8/P7/8/8/8/8/8/k6K w - - 0 1".parse::<Fen>().unwrap().into_position(CastlingMode::Standard).unwrap(),
            ..Game::default()
        };
        assert_eq!(squares(&g.parse("a8=Q").unwrap()), (Square::A7, Square::A8, Some(Role::Queen)));
    }
}
