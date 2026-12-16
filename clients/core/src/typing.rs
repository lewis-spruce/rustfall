//! How a person types: a character at a time, each a little earlier or
//! later than the last, slower after a space or punctuation. Pure, so the
//! timing is tested without sleeping; the session posts what it says.

use std::time::Duration;

/// Jitter around the base gap: 28 ms becomes 18 to 45 ms.
const JITTER: (f64, f64) = (0.64, 1.6);

/// A small xorshift: the same text always types with the same rhythm, and
/// no dependency is needed for a wobble.
struct Wobble(u64);

impl Wobble {
    fn seeded(text: &str) -> Self {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in text.bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        Wobble(h | 1)
    }
    /// 0..1
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// How much longer the pause after `c` is.
fn linger(c: char) -> f64 {
    match c {
        ' ' => 1.8,
        '.' | ',' | ';' | ':' | '!' | '?' | '/' | '-' | '@' => 2.2,
        _ => 1.0,
    }
}

/// `text` as (pause before it, what to type): one character each when they
/// fit in `max` altogether, else the shortest runs of characters that do
/// (long text speeds up in small chunks). The first pause is zero, and the
/// pauses never add up to more than `max`.
pub fn schedule(text: &str, per_char: Duration, max: Duration) -> Vec<(Duration, String)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![];
    }
    let mut wobble = Wobble::seeded(text);
    let base = per_char.as_secs_f64();
    // The pause before character i (i >= 1).
    let gaps: Vec<f64> = (0..chars.len())
        .map(|i| {
            let w = JITTER.0 + (JITTER.1 - JITTER.0) * wobble.next();
            if i == 0 { 0.0 } else { base * w * linger(chars[i - 1]) }
        })
        .collect();
    let total: f64 = gaps.iter().sum();
    let budget = max.as_secs_f64();
    let size = if total > budget && budget > 0.0 { (total / budget).ceil() as usize } else { 1 };
    let mut out: Vec<(f64, String)> =
        chars.chunks(size).enumerate().map(|(j, run)| (gaps[j * size], run.iter().collect())).collect();
    let sum: f64 = out.iter().map(|(g, _)| g).sum();
    if sum > budget {
        let k = if sum > 0.0 { budget / sum } else { 0.0 };
        out.iter_mut().for_each(|(g, _)| *g *= k);
    }
    out.into_iter().map(|(g, s)| (Duration::from_secs_f64(g), s)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS28: Duration = Duration::from_millis(28);
    const CAP: Duration = Duration::from_millis(2500);

    fn total(s: &[(Duration, String)]) -> Duration {
        s.iter().map(|(g, _)| *g).sum()
    }

    #[test]
    fn a_short_text_types_a_character_at_a_time_with_a_human_wobble() {
        let s = schedule("lichess.org", MS28, CAP);
        assert_eq!(s.len(), 11);
        assert_eq!(s.iter().map(|(_, c)| c.as_str()).collect::<String>(), "lichess.org");
        assert_eq!(s[0].0, Duration::ZERO);
        // Between 18 ms and 45 ms, before the extra pause after punctuation.
        for (i, (gap, _)) in s.iter().enumerate().skip(1) {
            let after = "lichess.org".chars().nth(i - 1).unwrap();
            let k = linger(after);
            assert!(*gap >= Duration::from_secs_f64(0.0179 * k) && *gap <= Duration::from_secs_f64(0.0451 * k), "{i}: {gap:?}");
        }
        let distinct: std::collections::BTreeSet<u128> = s.iter().skip(1).map(|(g, _)| g.as_micros()).collect();
        assert!(distinct.len() > 5, "the rhythm is not a metronome");
        assert_eq!(schedule("lichess.org", MS28, CAP), s, "the same text types the same way");
    }

    #[test]
    fn spaces_and_punctuation_take_a_little_longer() {
        let text = "abc de. fgh ij. klm no. pqr st. uvw xy. ";
        let (s, chars): (_, Vec<char>) = (schedule(text, MS28, CAP), text.chars().collect());
        assert_eq!(s.len(), chars.len(), "fits one at a time");
        let mean = |pick: &dyn Fn(char) -> bool| {
            let g: Vec<f64> = (1..chars.len()).filter(|i| pick(chars[i - 1])).map(|i| s[i].0.as_secs_f64()).collect();
            g.iter().sum::<f64>() / g.len() as f64
        };
        let (letters, space, stop) = (mean(&|c| c.is_alphabetic()), mean(&|c| c == ' '), mean(&|c| c == '.'));
        assert!(space > letters * 1.3 && stop > letters * 1.5, "{letters} {space} {stop}");
    }

    #[test]
    fn long_text_speeds_up_in_chunks_and_never_passes_the_cap() {
        for n in [60, 200, 1000, 5000] {
            let text: String = "the quick brown fox. ".chars().cycle().take(n).collect();
            let s = schedule(&text, MS28, CAP);
            assert!(total(&s) <= CAP, "{n}: {:?}", total(&s));
            assert_eq!(s.iter().map(|(_, c)| c.as_str()).collect::<String>(), text, "nothing lost or reordered");
            if n >= 200 {
                assert!(s.len() < n && s.iter().all(|(_, c)| c.chars().count() <= 1 + n / 50 + 8), "small chunks at {n}");
            }
        }
        // Just over what fits one at a time: chunks of two.
        let text = "a".repeat(120);
        assert!(schedule(&text, MS28, CAP).iter().all(|(_, c)| c.len() <= 2));
    }

    #[test]
    fn edge_cases() {
        assert!(schedule("", MS28, CAP).is_empty());
        assert_eq!(schedule("a", MS28, CAP), vec![(Duration::ZERO, "a".to_string())]);
        // Multi-byte characters stay whole.
        let s = schedule("héllo ✓", MS28, CAP);
        assert_eq!(s.iter().map(|(_, c)| c.as_str()).collect::<String>(), "héllo ✓");
        // No time at all: everything at once, never a panic.
        let s = schedule("abc", MS28, Duration::ZERO);
        assert!(total(&s).is_zero());
    }
}
