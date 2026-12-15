//! `rustfall bench live`: Live mode vs the planner loop on FixtureApp.
//!
//! Each run: fresh FixtureApp (opened in the background, never activated),
//! the headless native client in background mode limited to FixtureApp, an
//! in-process brain, and a scripted spoken request from a WAV generated with
//! macOS `say` (no microphone). Completion is verified independently by
//! reading FixtureApp's labels over AX with `rustfall read`.
//!
//! This module holds the parts that stand alone (audio, calibration, the
//! FixtureApp and client helpers, accounting and the results table). The
//! timed runs drive an in-process server session, which lives in
//! `crate::server`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Serialize;

use crate::error::{Error, Result};

/// A person pauses between the two instructions; `say` needs the pause spelled out.
pub const REQUEST: &str = "Search for Jev, J E V. [[slnc 800]] Then open the second result.";
pub const REQUEST_TEXT: &str = "Search for Jev, J E V. Then open the second result.";
pub const EXPECT_SEARCH: &str = "Results for Jev";
pub const EXPECT_OPEN: &str = "Opened Jev result 2";
pub const CHUNK_S: f64 = 0.04;

/// Media header: kind (u8), session clock (f64), seq (u32), big-endian.
pub fn media_header(kind: u8, t: f64, seq: u32) -> Vec<u8> {
    let mut h = vec![kind];
    h.extend_from_slice(&t.to_be_bytes());
    h.extend_from_slice(&seq.to_be_bytes());
    h
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RunResult {
    pub mode: String,
    pub run: u32,
    pub ok: bool,
    pub speech_start: Option<f64>,
    pub speech_end: Option<f64>,
    pub first_action: Option<f64>,
    pub search_done: Option<f64>,
    pub verified: Option<f64>,
    /// speech end -> first action (negative: before you finish)
    pub end_to_first_ms: Option<f64>,
    pub start_to_first_ms: Option<f64>,
    pub action_to_verified_ms: Option<f64>,
    pub end_to_verified_ms: Option<f64>,
    pub frames_to_model: u64,
    pub active_s: f64,
    pub frames_per_min: f64,
    pub cost_usd: f64,
    pub cost_per_min: f64,
    pub model_calls: u64,
    pub decisions: u64,
    pub grounder_calls: u64,
    pub guard_passed: u64,
    pub guard_blocked: u64,
    pub guard_held: u64,
    pub guard_tripped: Option<String>,
    pub actions: Vec<String>,
    pub notes: Vec<String>,
}

impl RunResult {
    pub fn new(mode: &str, run: u32) -> Self {
        RunResult {
            mode: mode.into(),
            run,
            ..Default::default()
        }
    }
}

// ------------------------------------------------------------------ audio

/// Speak `text` into a 24 kHz 16-bit mono WAV with macOS `say` + `afconvert`.
pub fn make_wav(text: &str, out: &Path) -> Result<PathBuf> {
    let aiff = out.with_extension("aiff");
    let run = |argv: &[&str]| -> Result<()> {
        let ok = std::process::Command::new(argv[0])
            .args(&argv[1..])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            Ok(())
        } else {
            Err(Error::runtime(format!("{} failed", argv[0])))
        }
    };
    run(&["say", "-o", &aiff.to_string_lossy(), text])?;
    run(&[
        "afconvert",
        "-f",
        "WAVE",
        "-d",
        "LEI16@24000",
        "-c",
        "1",
        &aiff.to_string_lossy(),
        &out.to_string_lossy(),
    ])?;
    let _ = std::fs::remove_file(&aiff);
    Ok(out.to_path_buf())
}

/// (PCM16LE frames, sample rate) of a 16-bit mono PCM WAV.
pub fn read_wav(path: &Path) -> Result<(Vec<u8>, u32)> {
    let data = std::fs::read(path)
        .map_err(|e| Error::new("OSError", format!("{}: {e}", path.display())))?;
    parse_wav(&data)
}

pub fn parse_wav(data: &[u8]) -> Result<(Vec<u8>, u32)> {
    let bad = || Error::value("not a WAV file");
    if data.len() < 12 || &data[..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(bad());
    }
    let (mut pos, mut fmt): (usize, Option<(u16, u16, u32, u16)>) = (12, None);
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = &data[pos + 8..(pos + 8 + size).min(data.len())];
        if id == b"fmt " && body.len() >= 16 {
            let u16at = |i: usize| u16::from_le_bytes([body[i], body[i + 1]]);
            fmt = Some((
                u16at(0),
                u16at(2),
                u32::from_le_bytes(body[4..8].try_into().unwrap()),
                u16at(14),
            ));
        } else if id == b"data" {
            let (tag, channels, rate, bits) = fmt.ok_or_else(bad)?;
            if tag != 1 || bits != 16 || channels != 1 {
                return Err(Error::value("need 16-bit mono WAV"));
            }
            return Ok((body[..body.len() / 2 * 2].to_vec(), rate));
        }
        pos += 8 + size + (size & 1);
    }
    Err(bad())
}

/// (first, last) voiced second, from 20 ms RMS frames.
pub fn voiced_span(pcm: &[u8], rate: u32, threshold_db: f64) -> (f64, f64) {
    let a: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    let step = (rate / 50).max(1) as usize;
    let mut voiced = vec![];
    for i in (0..a.len()).step_by(step) {
        let seg = &a[i..(i + step).min(a.len())];
        let rms = (seg.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / seg.len() as f64).sqrt()
            / 32768.0;
        if rms > 0.0 && 20.0 * rms.log10() > threshold_db {
            voiced.push(i as f64 / rate as f64);
        }
    }
    match (voiced.first(), voiced.last()) {
        (Some(f), Some(l)) => (*f, l + 0.02),
        _ => (0.0, a.len() as f64 / rate as f64),
    }
}

// ------------------------------------------------------------- accounting

/// Decisions API: $0.10 per 1M input tokens, output free. ~300 text tokens
/// per call plus ~1,600 per 1280 px screenshot.
pub fn decision_cost(calls: u64, images: u64) -> f64 {
    (calls * 300 + images * 1600) as f64 * 0.10 / 1e6
}

pub fn median(xs: impl IntoIterator<Item = Option<f64>>) -> Option<f64> {
    let mut v: Vec<f64> = xs.into_iter().flatten().collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

pub fn fmt(v: Option<f64>, nd: usize) -> String {
    match v {
        None => "-".into(),
        Some(v) => format!("{v:.nd$}"),
    }
}

type Row = (&'static str, fn(&[&RunResult]) -> String);

/// The median-over-runs Markdown table, live first.
pub fn table(results: &[RunResult]) -> String {
    let rows: Vec<Row> = vec![
        ("Runs verified", |rs| {
            format!("{}/{}", rs.iter().filter(|r| r.ok).count(), rs.len())
        }),
        ("Speech end -> first action (ms)", |rs| {
            fmt(median(rs.iter().map(|r| r.end_to_first_ms)), 0)
        }),
        ("Speech start -> first action (ms)", |rs| {
            fmt(median(rs.iter().map(|r| r.start_to_first_ms)), 0)
        }),
        ("First action -> verified (ms)", |rs| {
            fmt(median(rs.iter().map(|r| r.action_to_verified_ms)), 0)
        }),
        ("Speech end -> verified (ms)", |rs| {
            fmt(median(rs.iter().map(|r| r.end_to_verified_ms)), 0)
        }),
        ("Frames to the model per minute", |rs| {
            fmt(median(rs.iter().map(|r| Some(r.frames_per_min))), 1)
        }),
        ("Model calls (tool calls / planner turns)", |rs| {
            fmt(median(rs.iter().map(|r| Some(r.model_calls as f64))), 1)
        }),
        ("Decisions calls", |rs| {
            fmt(median(rs.iter().map(|r| Some(r.decisions as f64))), 1)
        }),
        ("Cost per run (USD, paid-tier prices)", |rs| {
            fmt(median(rs.iter().map(|r| Some(r.cost_usd))), 4)
        }),
        ("Cost per active minute (USD)", |rs| {
            fmt(median(rs.iter().map(|r| Some(r.cost_per_min))), 4)
        }),
        ("Frames checked by the guard (total)", |rs| {
            rs.iter()
                .map(|r| r.guard_passed + r.guard_blocked)
                .sum::<u64>()
                .to_string()
        }),
        ("Frames held by the guard, new size (total)", |rs| {
            rs.iter().map(|r| r.guard_held).sum::<u64>().to_string()
        }),
        ("Frames blocked by the guard (total)", |rs| {
            rs.iter().map(|r| r.guard_blocked).sum::<u64>().to_string()
        }),
    ];
    let mut modes: Vec<&str> = results.iter().map(|r| r.mode.as_str()).collect();
    modes.sort();
    modes.dedup();
    modes.sort_by_key(|m| *m != "live");
    let mut lines = vec![
        format!("| Median over runs | {} |", modes.join(" | ")),
        format!("|---|{}", "---:|".repeat(modes.len())),
    ];
    for (name, func) in rows {
        let cells: Vec<String> = modes
            .iter()
            .map(|m| func(&results.iter().filter(|r| r.mode == *m).collect::<Vec<_>>()))
            .collect();
        lines.push(format!("| {name} | {} |", cells.join(" | ")));
    }
    lines.join("\n")
}

// ------------------------------------------------------------------ bench

/// Runs a native-client command: argv -> (exit code, stdout).
pub type Runner = Arc<dyn Fn(Vec<String>) -> BoxFuture<'static, (i32, String)> + Send + Sync>;

/// The real runner: the child's stderr is discarded.
pub fn process_runner() -> Runner {
    Arc::new(|argv: Vec<String>| {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                match std::process::Command::new(&argv[0])
                    .args(&argv[1..])
                    .stderr(std::process::Stdio::null())
                    .output()
                {
                    Ok(o) => (
                        o.status.code().unwrap_or(-1),
                        String::from_utf8_lossy(&o.stdout).into_owned(),
                    ),
                    Err(_) => (-1, String::new()),
                }
            })
            .await
            .unwrap_or((-1, String::new()))
        })
    })
}

pub struct Bench {
    pub rustfall: PathBuf,
    pub fixture: PathBuf,
    pub out_dir: PathBuf,
    pub runner: Runner,
    /// Skip relaunching FixtureApp (tests).
    pub skip_fixture_up: bool,
    /// Seconds per poll sleep (tests set 0).
    pub poll_s: f64,
}

impl Bench {
    pub fn new(rustfall: PathBuf, fixture: PathBuf, out_dir: PathBuf) -> Self {
        Bench {
            rustfall,
            fixture,
            out_dir,
            runner: process_runner(),
            skip_fixture_up: false,
            poll_s: 1.0,
        }
    }

    async fn sleep(&self, s: f64) {
        if self.poll_s > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(s * self.poll_s)).await;
        }
    }

    async fn client(&self, args: &[&str]) -> (i32, String) {
        let mut argv = vec![self.rustfall.to_string_lossy().into_owned()];
        argv.extend(args.iter().map(|s| s.to_string()));
        (self.runner)(argv).await
    }

    pub async fn read_label(&self, ident: &str) -> String {
        self.client(&["read", "--app", "FixtureApp", "--id", ident])
            .await
            .1
            .trim()
            .to_string()
    }

    async fn locate(&self, ident: &str, in_app_frame: bool) -> Result<String> {
        let mut args = vec!["locate", "--app", "FixtureApp", "--id", ident];
        if in_app_frame {
            args.push("--in-app-frame");
        }
        let (code, out) = self.client(&args).await;
        let xy: Vec<&str> = out.split_whitespace().collect();
        if code != 0
            || xy.len() != 2
            || !xy
                .iter()
                .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(Error::runtime(format!(
                "calibration failed: no FixtureApp coordinates for {ident}"
            )));
        }
        Ok(xy.join(" "))
    }

    /// Scripts for the offline planner (`fake:fixture`): the fake model cannot
    /// see, so its two turns use FixtureApp's real AX positions, measured once
    /// by searching locally (rustfall act, background mode).
    pub async fn calibrate(&self) -> Result<Vec<String>> {
        self.fixture_up().await?;
        // Local act uses display pixels. The brain receives a crop of FixtureApp.
        let display_field = self.locate("search-field", false).await?;
        let click = format!("click {display_field}");
        let (code, _) = self
            .client(&[
                "act",
                "--mode",
                "background",
                "--app",
                "FixtureApp",
                &click,
                "type \"Jev\"",
                "press enter",
            ])
            .await;
        if code != 0 {
            return Err(Error::runtime(
                "calibration failed: the native client could not prepare FixtureApp",
            ));
        }
        self.sleep(0.5).await;
        // act can print command failures without exiting nonzero.
        if self.read_label("result-label").await != EXPECT_SEARCH {
            return Err(Error::runtime(
                "calibration failed: FixtureApp did not show the expected search result",
            ));
        }
        let field = self.locate("search-field", true).await?;
        let second = self.locate("result-2", true).await?;
        Ok(vec![
            format!("click {field}\ntype \"Jev\"\npress enter\n"),
            format!("click {second}\ndone \"opened the second result\"\n"),
        ])
    }

    pub async fn fixture_up(&self) -> Result<()> {
        if self.skip_fixture_up {
            return Ok(());
        }
        let _ = std::process::Command::new("pkill")
            .args(["-x", "FixtureApp"])
            .status();
        self.sleep(0.5).await;
        let ok = std::process::Command::new("open")
            .arg("-g")
            .arg("-n")
            .arg(&self.fixture)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return Err(Error::runtime("could not open FixtureApp"));
        }
        for _ in 0..40 {
            self.sleep(0.25).await;
            if self.read_label("opened-label").await == "Nothing opened" {
                return Ok(());
            }
        }
        Err(Error::runtime(
            "FixtureApp did not come up (Accessibility permission for this terminal?)",
        ))
    }

    /// Start the headless client against `brain_url` and wait until
    /// `connected()` reports its session. On failure the child is killed and
    /// reaped and the log is closed before the error returns.
    pub async fn client_up(
        &self,
        brain_url: &str,
        log_path: &Path,
        mut connected: impl FnMut() -> bool,
    ) -> Result<std::process::Child> {
        let fh =
            std::fs::File::create(log_path).map_err(|e| Error::new("OSError", e.to_string()))?;
        let err = fh
            .try_clone()
            .map_err(|e| Error::new("OSError", e.to_string()))?;
        let mut child = std::process::Command::new(&self.rustfall)
            .args([
                "connect",
                "--brain",
                brain_url,
                "--mode",
                "background",
                "--target-app",
                "FixtureApp",
                "--capture",
                "app",
            ])
            .args(["--confirm", "yes", "--fps", "4"])
            .stdout(fh)
            .stderr(err)
            .spawn()
            .map_err(|e| {
                Error::new(
                    "OSError",
                    format!("cannot start {}: {e}", self.rustfall.display()),
                )
            })?;
        for _ in 0..100 {
            self.sleep(0.1).await;
            if connected() {
                return Ok(child);
            }
        }
        let _ = child.kill(); // the client may have exited already
        let _ = child.wait();
        let log = std::fs::read_to_string(log_path).unwrap_or_default();
        if log.contains("no capturable window") {
            return Err(Error::runtime(
                "FixtureApp is not on screen (another Space?): the client captures nothing, so the bench cannot run",
            ));
        }
        Err(Error::runtime(format!(
            "rustfall did not connect or send frames (see {})",
            log_path.display()
        )))
    }
}

/// (native client, FixtureApp) paths: overrides or the bundle build output
/// under `root`.
pub fn default_paths(
    root: &Path,
    rustfall: Option<&str>,
    fixture: Option<&str>,
) -> (PathBuf, PathBuf) {
    (
        rustfall
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("clients/macos-app/build/rustfall-macos")),
        fixture
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("clients/macos-app/build/FixtureApp.app")),
    )
}

/// The repository root this binary was built from (bundle builds live there).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}
