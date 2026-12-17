//! How a person moves a mouse and types, as plans the session and the input
//! backends play back. Pure and seeded, so every rhythm, slip and path is
//! tested without sleeping or touching input.
//!
//! - Typing: a rhythm that depends on the key pair (hands alternating is
//!   quicker than one hand, a far reach slower), quick bursts inside a word,
//!   pauses after spaces and punctuation, now and then a longer think. In
//!   [`Style::Human`] a few slips in ordinary words (a neighbouring key, two
//!   letters swapped, a doubled or dropped letter), noticed a few characters
//!   later and fixed with backspace. The text a plan leaves in the field is
//!   always exactly the text asked for.
//! - Moving: one fast sweep that lands a little short or past, then one or
//!   two small corrections; a slight curve, a smooth rise and fall in speed,
//!   and a duration that grows with distance and shrinks with target size
//!   (Fitts's law).

use std::time::Duration;

/// How human the input looks. `Fast` is the old behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Style {
    Fast,
    /// A person's rhythm and paths, no slips.
    #[default]
    Natural,
    /// The same, with typing slips that are fixed.
    Human,
}

impl Style {
    pub fn parse(s: &str) -> Option<Style> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fast" => Some(Style::Fast),
            "natural" => Some(Style::Natural),
            "human" | "very human" | "very-human" => Some(Style::Human),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Style::Fast => "fast",
            Style::Natural => "natural",
            Style::Human => "human",
        }
    }
}

/// A small xorshift: the same input always plays the same way.
pub struct Rng(u64);

impl Rng {
    pub fn seeded(seed: &str) -> Self {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in seed.bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        Rng(h | 1)
    }
    /// 0..1
    pub fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.unit()
    }
    /// Roughly normal, mean 0, sd 1.
    pub fn gauss(&mut self) -> f64 {
        (0..4).map(|_| self.unit()).sum::<f64>() * 1.732 - 3.464
    }
}

// ------------------------------------------------------------------ typing

/// One step of typing.
#[derive(Debug, Clone, PartialEq)]
pub enum Key {
    Text(String),
    Backspace,
}

const ROWS: [&str; 4] = ["`1234567890-=", "qwertyuiop[]\\", "asdfghjkl;'", "zxcvbnm,./"];

/// Row and column of a key on a QWERTY keyboard (rows offset like a real one).
fn pos(c: char) -> Option<(f64, f64)> {
    let c = c.to_ascii_lowercase();
    ROWS.iter().enumerate().find_map(|(r, row)| row.find(c).map(|i| (r as f64, i as f64 + [0.0, 0.5, 0.75, 1.25][r])))
}

/// Typed by the left hand.
fn left(c: char) -> Option<bool> {
    pos(c).map(|(_, x)| x < 6.0)
}

/// A key next to `c` on the same row, keeping its case.
fn neighbour(c: char, rng: &mut Rng) -> Option<char> {
    let lower = c.to_ascii_lowercase();
    let row = ROWS.iter().find(|r| r.contains(lower))?;
    let chars: Vec<char> = row.chars().collect();
    let i = chars.iter().position(|&k| k == lower)?;
    let pick = if i == 0 {
        1
    } else if i + 1 == chars.len() || rng.unit() < 0.5 {
        i - 1
    } else {
        i + 1
    };
    let n = *chars.get(pick)?;
    if !n.is_ascii_alphabetic() {
        return None;
    }
    Some(if c.is_ascii_uppercase() { n.to_ascii_uppercase() } else { n })
}

/// Seconds between `a` and the next key `b` before jitter, at `base`.
fn gap(a: char, b: char, base: f64) -> f64 {
    let mut k = 1.0;
    if a == ' ' {
        k *= 1.5; // a new word
    }
    if matches!(a, '.' | ',' | ';' | ':' | '!' | '?') {
        k *= 2.6;
    }
    if a == b {
        k *= 0.9;
    }
    match (left(a), left(b), pos(a), pos(b)) {
        (Some(la), Some(lb), _, _) if la != lb => k *= 0.75, // hands alternate
        (_, _, Some((ra, xa)), Some((rb, xb))) => k *= 1.0 + 0.08 * ((ra - rb).abs() + (xa - xb).abs()).min(5.0),
        _ => k *= 1.2, // a symbol or a letter off the main keys
    }
    if b.is_ascii_uppercase() || "!@#$%^&*()_+{}|:\"<>?~".contains(b) {
        k *= 1.35; // shift first
    }
    base * k
}

/// Whether slips are safe in this text at all: plain prose. Never in web or
/// email addresses, paths, code, numbers or anything without a space that
/// looks like an identifier (a password, a code, a postcode).
pub fn prose(text: &str) -> bool {
    let words = text.split_whitespace().count();
    let digits = text.chars().filter(char::is_ascii_digit).count();
    words >= 2
        && digits * 5 < text.chars().count()
        && !text.contains(['@', '/', '\\', '{', '}', '<', '>', '$', '`', '|', '=', '_', '\n', '\t'])
        && !text.contains("://")
        && !text.contains("www.")
}

/// Per-character base in seconds and the most the whole text may take.
fn tempo(style: Style) -> (f64, f64) {
    match style {
        Style::Fast => (0.028, 2.5),
        Style::Natural => (0.075, 9.0),
        Style::Human => (0.11, 14.0),
    }
}

/// How often a letter in an ordinary word slips (Human only).
const SLIP_RATE: f64 = 0.025;

/// `text` as (pause before it, key): what to type and when. Slips only in
/// [`Style::Human`], only in letters of words of three or more letters, and
/// only when `slips` allows and the text is [`prose`]. The field always ends
/// up holding exactly `text`. The pauses add up to at most the style's
/// budget: long text speeds up.
pub fn type_plan(text: &str, style: Style, slips: bool) -> Vec<(Duration, Key)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![];
    }
    let mut rng = Rng::seeded(text);
    let (base, budget) = tempo(style);
    if style == Style::Fast {
        return crate::typing::schedule(text, Duration::from_secs_f64(base), Duration::from_secs_f64(budget))
            .into_iter()
            .map(|(d, t)| (d, Key::Text(t)))
            .collect();
    }
    let slips = slips && style == Style::Human && prose(text);
    let in_word = |i: usize| {
        let start = chars[..i].iter().rposition(|c| !c.is_alphabetic()).map_or(0, |p| p + 1);
        let end = chars[i..].iter().position(|c| !c.is_alphabetic()).map_or(chars.len(), |p| i + p);
        end - start >= 3 && chars[i].is_ascii_alphabetic()
    };
    let mut out: Vec<(f64, Key)> = Vec::new();
    let mut prev = ' ';
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut g = if out.is_empty() { 0.0 } else { gap(prev, c, base) * rng.range(0.7, 1.45) };
        // Now and then a moment's thought between words.
        if prev == ' ' && rng.unit() < 0.04 {
            g += rng.range(0.25, 0.6);
        }
        if slips && i + 1 < chars.len() && in_word(i) && rng.unit() < SLIP_RATE {
            // Type the slip, carry on a little, notice, back up, retype.
            let kind = rng.unit();
            let wrong: Vec<char> = if kind < 0.45 {
                neighbour(c, &mut rng).map(|n| vec![n]).unwrap_or_else(|| vec![c])
            } else if kind < 0.7 && chars[i + 1].is_alphabetic() && chars[i + 1] != c {
                vec![chars[i + 1], c] // two letters swapped
            } else if kind < 0.85 {
                vec![c, c] // doubled
            } else {
                vec![] // dropped: the next letter comes early
            };
            let consumed = match wrong.len() {
                2 if wrong[0] != wrong[1] => 2,
                _ => 1,
            };
            if wrong.iter().collect::<String>() != chars[i..i + consumed].iter().collect::<String>() {
                // Typed as it went wrong, then a few more letters before it is seen.
                let mut typed: Vec<char> = wrong.clone();
                let more = (rng.unit() * 4.0) as usize;
                let tail: Vec<char> = chars[i + consumed..].iter().take(more).copied().collect();
                typed.extend(&tail);
                if wrong.is_empty() && typed.is_empty() {
                    typed.push(chars[i + consumed.min(chars.len() - i - 1)]);
                }
                let mut p = prev;
                for (k, t) in typed.iter().enumerate() {
                    let gg = if k == 0 { g } else { gap(p, *t, base) * rng.range(0.7, 1.3) };
                    out.push((gg, Key::Text(t.to_string())));
                    p = *t;
                }
                // Notice it, then back up over everything since the slip.
                let mut first = true;
                for _ in 0..typed.len() {
                    let gg = if first { rng.range(0.22, 0.5) } else { rng.range(0.06, 0.11) };
                    first = false;
                    out.push((gg, Key::Backspace));
                }
                // Retype from the slip, a touch more carefully.
                let mut p = ' ';
                let fixed: Vec<char> = chars[i..i + consumed].iter().copied().chain(tail.iter().copied()).collect();
                for (k, t) in fixed.iter().enumerate() {
                    let gg = if k == 0 { rng.range(0.12, 0.25) } else { gap(p, *t, base) * rng.range(0.9, 1.4) };
                    out.push((gg, Key::Text(t.to_string())));
                    p = *t;
                }
                prev = p;
                i += consumed + tail.len();
                continue;
            }
        }
        out.push((g, Key::Text(c.to_string())));
        prev = c;
        i += 1;
    }
    // Fit the budget: long text speeds up evenly.
    let total: f64 = out.iter().map(|(g, _)| g).sum();
    let k = if total > budget { budget / total } else { 1.0 };
    out.into_iter().map(|(g, key)| (Duration::from_secs_f64(g * k), key)).collect()
}

/// What a field holds after `plan` is typed into it, empty to begin with.
pub fn result_of(plan: &[(Duration, Key)]) -> String {
    let mut s = String::new();
    for (_, k) in plan {
        match k {
            Key::Text(t) => s.push_str(t),
            Key::Backspace => {
                s.pop();
            }
        }
    }
    s
}

// ------------------------------------------------------------------ mouse

/// How long a move of `distance` points onto a target `width` points wide
/// takes, in seconds (Fitts's law, tuned to a quick mouse user).
pub fn move_seconds(distance: f64, width: f64, style: Style) -> f64 {
    if style == Style::Fast || distance < 1.0 {
        return 0.0;
    }
    let id = (distance / width.max(8.0) + 1.0).log2();
    let t = 0.09 + 0.085 * id;
    match style {
        Style::Human => t * 1.15,
        _ => t,
    }
    .clamp(0.12, 0.9)
}

/// Points along a person's move from `from` to `to`, with the time of each
/// from the start (seconds); the last point is exactly `to`. One sweep lands
/// a little short or past and off the line, then one or two corrections.
/// `seed` varies the path between moves.
pub fn mouse_path(from: (f64, f64), to: (f64, f64), width: f64, style: Style, seed: &str) -> Vec<((f64, f64), f64)> {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let d = dx.hypot(dy);
    let total = move_seconds(d, width, style);
    if total <= 0.0 {
        return vec![(to, 0.0)];
    }
    let mut rng = Rng::seeded(&format!("{seed}|{:.0},{:.0}|{:.0},{:.0}", from.0, from.1, to.0, to.1));
    let (ux, uy) = (dx / d, dy / d);
    let (nx, ny) = (-uy, ux);
    // Where the sweep lands: 92-104% of the way, a little off the line.
    let reach = rng.range(0.92, 1.04);
    let side = rng.gauss() * (d * 0.025).min(14.0);
    let land = (from.0 + dx * reach + nx * side, from.1 + dy * reach + ny * side);
    // A gentle arc: the control point off the line, its side by direction.
    let bend = rng.range(0.04, 0.12) * d.min(600.0) * if rng.unit() < 0.5 { 1.0 } else { -1.0 };
    let ctrl = (from.0 + dx * 0.5 + nx * bend, from.1 + dy * 0.5 + ny * bend);
    let sweep_t = total * 0.78;
    let mut out = Vec::new();
    // Samples every ~8 ms, minimum-jerk timing (smooth start and stop).
    let n = ((sweep_t / 0.008).ceil() as usize).clamp(6, 90);
    for k in 1..=n {
        let u = k as f64 / n as f64;
        let s = 10.0 * u.powi(3) - 15.0 * u.powi(4) + 6.0 * u.powi(5);
        let (a, b, c) = ((1.0 - s) * (1.0 - s), 2.0 * (1.0 - s) * s, s * s);
        let tremor = if style == Style::Human { rng.gauss() * 0.35 } else { 0.0 };
        let p = (a * from.0 + b * ctrl.0 + c * land.0 + tremor, a * from.1 + b * ctrl.1 + c * land.1 + tremor);
        out.push((p, sweep_t * u));
    }
    // Corrections: one, or two for a long or small target.
    let corrections = if d > 500.0 || width < 20.0 { 2 } else { 1 };
    let mut at = land;
    let mut t0 = sweep_t;
    let left = total - sweep_t;
    for c in 0..corrections {
        let last = c + 1 == corrections;
        let goal = if last { to } else { (to.0 + (at.0 - to.0) * 0.25, to.1 + (at.1 - to.1) * 0.25) };
        let span = left / corrections as f64;
        let m = 5;
        for k in 1..=m {
            let u = k as f64 / m as f64;
            let s = 10.0 * u.powi(3) - 15.0 * u.powi(4) + 6.0 * u.powi(5);
            out.push(((at.0 + (goal.0 - at.0) * s, at.1 + (goal.1 - at.1) * s), t0 + span * u));
        }
        at = goal;
        t0 += span;
    }
    if let Some(last) = out.last_mut() {
        last.0 = to;
    }
    out
}

/// Where a person clicks in a target: near its centre, never outside it.
pub fn click_point(rect: [f64; 4], seed: &str) -> (f64, f64) {
    let mut rng = Rng::seeded(seed);
    let [x, y, w, h] = rect;
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let jx = (rng.gauss() * w * 0.12).clamp(-w * 0.3, w * 0.3);
    let jy = (rng.gauss() * h * 0.12).clamp(-h * 0.3, h * 0.3);
    (cx + jx, cy + jy)
}

/// A press's dwell before the button goes down, and how long it is held (ms).
pub fn click_timing(style: Style, seed: &str) -> (u64, u64) {
    let mut rng = Rng::seeded(seed);
    match style {
        Style::Fast => (0, 0),
        Style::Natural => (rng.range(40.0, 110.0) as u64, rng.range(55.0, 95.0) as u64),
        Style::Human => (rng.range(80.0, 200.0) as u64, rng.range(60.0, 120.0) as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLES: &[&str] = &[
        "the deploy is done, thanks everyone",
        "Hey Priya, the deploy is done!",
        "Looks good to me. Ship it when you are ready",
        "Quarterly planning review moved to Wednesday afternoon",
        "a",
        "hello",
        "Thanks so much for the quick turnaround on this one",
    ];

    #[test]
    fn every_plan_leaves_exactly_the_text_asked_for() {
        for style in [Style::Fast, Style::Natural, Style::Human] {
            for t in SAMPLES {
                for salt in 0..40 {
                    let text = format!("{t} {salt}");
                    let plan = type_plan(&text, style, true);
                    assert_eq!(result_of(&plan), text, "{style:?}: {plan:?}");
                }
            }
        }
    }

    #[test]
    fn human_slips_happen_and_are_fixed_but_never_in_addresses_or_codes() {
        let slipped = (0..60)
            .filter(|i| {
                let text = format!("Looks good to me, ship it when you are ready number {i}");
                type_plan(&text, Style::Human, true).iter().any(|(_, k)| *k == Key::Backspace)
            })
            .count();
        assert!(slipped > 10, "only {slipped} of 60 slipped");
        for text in [
            "https://lichess.org",
            "alex.morgan@example.com",
            "hunter2Secret",
            "LS1 4AB",
            "NWTEAM15",
            "rm -rf /tmp/x",
            "12 34 56 78",
        ] {
            for style in [Style::Natural, Style::Human] {
                assert!(type_plan(text, style, true).iter().all(|(_, k)| *k != Key::Backspace), "{text}");
            }
        }
        // Natural and a caller that forbids slips never slip.
        let t = "Looks good to me, ship it when you are ready";
        assert!(type_plan(t, Style::Natural, true).iter().all(|(_, k)| *k != Key::Backspace));
        assert!(type_plan(t, Style::Human, false).iter().all(|(_, k)| *k != Key::Backspace));
    }

    #[test]
    fn rhythm_is_uneven_and_within_budget() {
        let plan = type_plan("the quick brown fox jumps over the lazy dog", Style::Natural, true);
        let gaps: Vec<f64> = plan.iter().skip(1).map(|(d, _)| d.as_secs_f64()).collect();
        let (lo, hi) = gaps.iter().fold((f64::MAX, 0.0f64), |(l, h), g| (l.min(*g), h.max(*g)));
        assert!(hi > lo * 2.0, "{lo} {hi}");
        let long = "word ".repeat(200);
        let total: f64 = type_plan(&long, Style::Human, true).iter().map(|(d, _)| d.as_secs_f64()).sum();
        assert!(total <= 14.01, "{total}");
    }

    #[test]
    fn a_path_sweeps_then_corrects_and_ends_on_the_target() {
        let (from, to) = ((100.0, 100.0), (900.0, 500.0));
        let path = mouse_path(from, to, 40.0, Style::Natural, "a");
        assert_eq!(path.last().unwrap().0, to);
        let times: Vec<f64> = path.iter().map(|(_, t)| *t).collect();
        assert!(times.windows(2).all(|w| w[1] > w[0]));
        let total = *times.last().unwrap();
        assert!((0.2..=0.9).contains(&total), "{total}");
        // Off the straight line somewhere: a curve, not a ruler.
        let off = path.iter().map(|((x, y), _)| ((y - 100.0) - (x - 100.0) * 0.5).abs()).fold(0.0, f64::max);
        assert!(off > 3.0, "{off}");
        assert_eq!(mouse_path(from, to, 40.0, Style::Fast, "a"), vec![(to, 0.0)]);
        // Far and small takes longer than near and big.
        assert!(move_seconds(1500.0, 10.0, Style::Natural) > move_seconds(100.0, 120.0, Style::Natural));
    }

    #[test]
    fn clicks_land_inside_the_target() {
        for i in 0..200 {
            let (x, y) = click_point([10.0, 20.0, 80.0, 24.0], &i.to_string());
            assert!((10.0..=90.0).contains(&x) && (20.0..=44.0).contains(&y));
        }
    }
}
