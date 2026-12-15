//! Local-only JSONL log of timings and events. Nothing ever leaves the machine.
//!
//! One file per session under `runs/`. Each line is a JSON object with `t`
//! (session seconds), `type` and fields. Frames are not stored, only their
//! sizes and timestamps. Typed text is stored, so treat runs/ as private.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;

use crate::clock::SessionClock;
use crate::error::{Error, Result};
use crate::pyfmt::{J, py_round};
use crate::tasks::create_private_dir;

pub struct Telemetry {
    pub clock: SessionClock,
    pub session_id: String,
    pub enabled: bool,
    pub path: Option<PathBuf>,
    fh: Mutex<Option<File>>,
}

/// `YYYYmmdd-HHMMSS-xxxxxx` in local time.
pub fn new_session_id() -> String {
    format!("{}-{}", local_timestamp(), random_hex(6))
}

pub fn random_hex(n: usize) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    while out.len() < n {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out[..n].to_string()
}

#[cfg(unix)]
fn local_timestamp() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
        as libc::time_t;
    // SAFETY: localtime_r writes into the zeroed tm we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(not(unix))]
fn local_timestamp() -> String {
    // UTC on platforms without localtime_r.
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let (days, rem) = (s.div_euclid(86_400), s.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(not(unix))]
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

impl Telemetry {
    pub fn new(runs_dir: impl AsRef<Path>, clock: SessionClock, session_id: Option<String>, enabled: bool) -> Result<Self> {
        let session_id = session_id.unwrap_or_else(new_session_id);
        let mut path = None;
        let mut fh = None;
        if enabled {
            let d = runs_dir.as_ref();
            // Typed text lands here: a new runs dir and every log are owner-only.
            create_private_dir(d)?;
            let p = d.join(format!("{session_id}.jsonl"));
            let mut o = OpenOptions::new();
            o.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            fh = Some(o.open(&p).map_err(|e| Error::new("OSError", e.to_string()))?);
            path = Some(p);
        }
        Ok(Telemetry { clock, session_id, enabled, path, fh: Mutex::new(fh) })
    }

    pub fn disabled(clock: SessionClock) -> Self {
        Telemetry { clock, session_id: new_session_id(), enabled: false, path: None, fh: Mutex::new(None) }
    }

    /// Append one record. `fields` must be a `J::Obj`.
    pub fn event(&self, type_: &str, fields: J) {
        let mut guard = self.fh.lock().unwrap();
        let Some(fh) = guard.as_mut() else { return };
        let mut rec = J::obj().with("t", py_round(self.clock.now(), 4)).with("type", type_);
        if let J::Obj(items) = fields {
            for (k, v) in items {
                rec.set(&k, v);
            }
        }
        let mut line = rec.dumps();
        line.push('\n');
        let _ = fh.write_all(line.as_bytes());
        let _ = fh.flush();
    }

    pub fn close(&self) {
        *self.fh.lock().unwrap() = None;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRecordError {
    pub line: usize,
    pub message: String,
    pub unterminated: bool,
}

impl std::fmt::Display for RunRecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

pub enum ReadError {
    Io(std::io::Error),
    Record(RunRecordError),
}

/// Read events in order, identifying a possibly interrupted final write.
/// Calls `on_event` for each complete record; stops at the first bad one.
pub fn iter_run(path: &Path, mut on_event: impl FnMut(Value)) -> std::result::Result<(), ReadError> {
    let f = File::open(path).map_err(ReadError::Io)?;
    let mut reader = BufReader::new(f);
    let mut lineno = 0;
    loop {
        let mut row = Vec::new();
        let n = reader.read_until(b'\n', &mut row).map_err(ReadError::Io)?;
        if n == 0 {
            return Ok(());
        }
        lineno += 1;
        if row.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let unterminated = !row.ends_with(b"\n");
        // Decode each record separately so a partial UTF-8 sequence at EOF
        // does not prevent earlier records from being read.
        let line = match std::str::from_utf8(&row) {
            Ok(s) => s,
            Err(e) => {
                return Err(ReadError::Record(RunRecordError {
                    line: lineno,
                    message: "invalid UTF-8".into(),
                    unterminated: unterminated && e.error_len().is_none(),
                }));
            }
        };
        let record: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return Err(ReadError::Record(RunRecordError {
                    line: lineno,
                    message: "invalid JSON record".into(),
                    unterminated,
                }));
            }
        };
        if !record.get("type").is_some_and(Value::is_string) {
            return Err(ReadError::Record(RunRecordError {
                line: lineno,
                message: "expected an event object with a string type".into(),
                unterminated: false,
            }));
        }
        on_event(record);
    }
}

pub fn read_run(path: &Path) -> std::result::Result<Vec<Value>, ReadError> {
    let mut out = Vec::new();
    iter_run(path, |e| out.push(e))?;
    Ok(out)
}
