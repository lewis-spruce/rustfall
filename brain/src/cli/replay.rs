//! `rustfall replay`: print a recorded run with its timing table.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::Io;
use crate::brain::timing_table;
use crate::clock::ActionTiming;
use crate::env::strerror;
use crate::pyfmt::py_repr;
use crate::telemetry::{ReadError, iter_run};

fn latest_in(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|p| {
            let m = std::fs::metadata(&p).ok()?.modified().ok()?;
            Some((m, p.file_name()?.to_string_lossy().into_owned(), p))
        })
        .max_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)))
        .map(|(_, _, p)| p)
}

/// Python's str() of a JSON value in a print (None, True, 'x' for nested).
fn py_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if !n.is_i64() && !n.is_u64() => crate::pyfmt::py_float_repr(f),
            _ => n.to_string(),
        },
        Some(other) => py_repr(&other.to_string()),
    }
}

fn t_of(ev: &Value) -> f64 {
    ev.get("t").and_then(Value::as_f64).unwrap_or(0.0)
}

pub fn cmd_replay(run: &Path, io: &mut Io) -> i32 {
    let mut path = run.to_path_buf();
    if path.is_dir() {
        match latest_in(&path) {
            Some(p) => path = p,
            None => {
                let _ = writeln!(io.out, "no runs in {}", path.display());
                return 1;
            }
        }
    }
    let mut events: Vec<Value> = Vec::new();
    let mut incomplete = false;
    match iter_run(&path, |ev| events.push(ev)) {
        Ok(()) => {}
        Err(ReadError::Record(exc)) => {
            if !exc.unterminated || events.is_empty() {
                let _ = writeln!(io.err, "cannot replay {}: {exc}", path.display());
                return 1;
            }
            incomplete = true;
            let _ = writeln!(io.err, "warning: {}: {exc} at the end of the log; showing complete records only", path.display());
        }
        Err(ReadError::Io(e)) => {
            let _ = writeln!(io.err, "cannot replay {}: {}", path.display(), strerror(&e));
            return 1;
        }
    }
    let mut timings = Vec::new();
    let _ = writeln!(io.out, "replay {}", path.display());
    for ev in &events {
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "session" => {
                let _ = writeln!(
                    io.out,
                    "session: provider={} decider={} live={}",
                    py_str(ev.get("provider")),
                    py_str(ev.get("decider")),
                    py_str(ev.get("live"))
                );
            }
            "turn" => {
                let _ =
                    writeln!(io.out, "[{:7.3}] turn {} frame #{}", t_of(ev), py_str(ev.get("turn")), py_str(ev.get("frame_seq")));
            }
            "turn_done" => {
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                for line in crate::pyfmt::py_splitlines(text) {
                    if !line.trim().is_empty() {
                        let _ = writeln!(io.out, "           | {line}");
                    }
                }
            }
            "timing" => timings.push(ActionTiming::from_record(ev)),
            "run_done" => {
                let summary = ev.get("summary").map(|v| py_str(Some(v))).unwrap_or_default();
                let _ = writeln!(io.out, "[{:7.3}] {}: {summary}", t_of(ev), py_str(ev.get("status")));
            }
            _ => {}
        }
    }
    if !timings.is_empty() {
        let _ = writeln!(io.out);
        let _ = writeln!(io.out, "{}", timing_table(&timings));
    }
    if incomplete { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use crate::cli::testio::run;
    use crate::clock::ActionTiming;
    use std::time::{Duration, SystemTime};

    fn tmp() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ff-replay-{}", crate::telemetry::random_hex(8)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn replay_selects_latest_app_session_by_modification_time() {
        let d = tmp();
        for (name, summary, secs) in [("z-older.jsonl", "old run", 1_700_000_000u64), ("a-newer.jsonl", "new run", 1_700_000_001)]
        {
            let p = d.join(name);
            std::fs::write(
                &p,
                format!("{{\"type\": \"run_done\", \"t\": 1.0, \"status\": \"done\", \"summary\": \"{summary}\"}}\n"),
            )
            .unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
        }
        let (code, out, _) = run(&["replay", d.to_str().unwrap()], None);
        assert_eq!(code, 0);
        assert!(out.contains("new run"));
    }

    #[test]
    fn replay_ignores_directories_with_jsonl_suffix() {
        let d = tmp();
        std::fs::create_dir(d.join("archive.jsonl")).unwrap();
        let (code, out, _) = run(&["replay", d.to_str().unwrap()], None);
        assert_eq!(code, 1);
        assert!(out.contains("no runs"));
    }

    fn timing_line() -> String {
        let mut t = ActionTiming::new(1, 1, "say \"hello\"");
        t.frame_t = Some(0.0);
        t.dispatched_t = Some(0.4);
        let mut rec = crate::pyfmt::J::obj().with("t", 0.4).with("type", "timing");
        if let crate::pyfmt::J::Obj(items) = t.to_json() {
            for (k, v) in items {
                rec.set(&k, v);
            }
        }
        rec.dumps()
    }

    #[test]
    fn replay_shows_timings_before_an_incomplete_final_record() {
        for tail in
            [&b"{\"type\": \"run_done\", \"summary\": \"truncated"[..], &b"{\"type\": \"run_done\", \"summary\": \"\xe2\x82"[..]]
        {
            let p = tmp().join("interrupted.jsonl");
            let mut body =
                format!("{{\"t\": 0, \"type\": \"session\", \"provider\": \"fake:offline\"}}\n{}\n", timing_line()).into_bytes();
            body.extend_from_slice(tail);
            std::fs::write(&p, body).unwrap();
            let (code, out, err) = run(&["replay", p.to_str().unwrap()], None);
            assert_eq!(code, 1);
            assert!(out.contains("provider=fake:offline"));
            assert!(out.contains("say \"hello\"") && out.contains("400"), "{out}");
            assert!(err.contains("line 3") && err.contains("showing complete records only"), "{err}");
        }
    }

    #[test]
    fn replay_reports_other_malformed_records_without_a_traceback() {
        for tail in [
            &b"{\"type\": \"run_done\"\n"[..],
            &b"[\"not an event\"]\n"[..],
            &b"{\"type\": \"unclosed\"\n{\"type\": \"session\"}\n"[..],
            &b"{\"type\": \"run_done\", \"summary\": \"\xe2\x82\n"[..],
            &b"\xff"[..],
        ] {
            let p = tmp().join("corrupt.jsonl");
            let mut body = b"{\"type\": \"session\"}\n".to_vec();
            body.extend_from_slice(tail);
            std::fs::write(&p, body).unwrap();
            let (code, out, err) = run(&["replay", p.to_str().unwrap()], None);
            assert_eq!(code, 1);
            assert!(err.contains("line 2") && err.contains("cannot replay"), "{err}");
            assert!(out.is_empty());
        }
    }

    #[test]
    fn replay_accepts_a_valid_final_record_without_newline() {
        let p = tmp().join("complete.jsonl");
        std::fs::write(&p, "{\"t\":1,\"type\":\"run_done\",\"status\":\"done\",\"summary\":\"complete\"}").unwrap();
        let (code, out, err) = run(&["replay", p.to_str().unwrap()], None);
        assert_eq!(code, 0);
        assert!(out.contains("done: complete"));
        assert!(err.is_empty());
    }

    #[test]
    fn read_run_remains_strict_for_benchmark_callers() {
        let p = tmp().join("partial.jsonl");
        std::fs::write(&p, "{\"type\": \"session\"}\n{\"type\":").unwrap();
        match crate::telemetry::read_run(&p) {
            Err(crate::telemetry::ReadError::Record(e)) => assert!(e.to_string().contains("line 2")),
            _ => panic!("expected a record error"),
        }
    }
}
