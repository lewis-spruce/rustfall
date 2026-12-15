//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|guide] [--private NAME] [--seconds N]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation.

use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::fakes;
use crate::privacy::{CaptureScope, TargetBinding};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use crate::session::{Client, ClientConfig};
use crate::transport::{Transport, WsTransport};

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: 30,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => {
                a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background or guide")?
            }
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if a.mode == Mode::Drive {
        return Err(
            "drive mode needs the app's consent flow, which this headless client does not have"
                .into(),
        );
    }
    Ok(a)
}

pub const USAGE: &str = "usage: --fake [--brain URL] [--text TEXT] [--mode dry-run|background|guide] [--private NAME] [--seconds N]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};

/// The backends and the capture scope one run uses: the scope names a real
/// display and, in Private mode, the app instance the client resolved.
pub struct Setup {
    pub backends: Backends,
    pub scope: CaptureScope,
}

/// The fake backends, with `--private NAME` bound to [`FAKE_TARGET`] on the
/// fake display.
pub fn fake_setup(a: &Args) -> Setup {
    let target = a.private.as_ref().map(|_| FAKE_TARGET);
    let backends = fakes::backends(target).0;
    let display = backends.capture.displays().first().map_or(1, |d| d.id);
    let scope = match &a.private {
        Some(name) => CaptureScope::Private {
            display,
            binding: FAKE_TARGET,
            name: name.clone(),
        },
        None => CaptureScope::FullScreen { display },
    };
    Setup { backends, scope }
}

/// `real` builds the OS backends and resolves `--private` to a running app.
pub fn main(client_name: &str, real: fn(&Args) -> Result<Setup, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let setup = if a.fake {
        fake_setup(&a)
    } else {
        match real(&a) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    match run(client_name, &a, setup) {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// How [`drive`] runs a started session.
#[derive(Debug, Clone)]
pub struct Drive {
    /// One request sent right after the first frame.
    pub text: Option<String>,
    pub frame_interval: Duration,
    pub until: Instant,
    /// Stop when the brain says the task is done or stopped.
    pub end_on_task: bool,
}

/// Run a started session: a first frame, the request, then the brain's
/// events and a frame every interval until the task ends (`end_on_task`),
/// time is up, or `tick` returns false. `tick` runs between messages, on
/// this thread. Returns whether the task ended.
pub fn drive<T: Transport>(
    c: &mut Client<T>,
    d: &Drive,
    mut tick: impl FnMut(&mut Client<T>) -> Result<bool, String>,
) -> Result<bool, String> {
    c.capture_once()?;
    if let Some(text) = &d.text {
        c.send_text(text)?;
    }
    let mut last_frame = Instant::now();
    while Instant::now() < d.until {
        if !tick(c)? {
            return Ok(false);
        }
        if let Some(BrainEvent::TaskUpdated(t)) = c.pump(Duration::from_millis(50))?
            && d.end_on_task
            && matches!(t.state.as_str(), "done" | "stopped")
        {
            return Ok(true);
        }
        if !c.stopped() && last_frame.elapsed() >= d.frame_interval {
            c.capture_once()?;
            last_frame = Instant::now();
        }
    }
    Ok(false)
}

/// Connect, send one request, answer the brain until the task ends or time is up.
pub fn run(client_name: &str, a: &Args, setup: Setup) -> Result<Vec<String>, String> {
    let mut cfg = ClientConfig::new(client_name);
    cfg.mode = a.mode;
    cfg.scope = setup.scope;
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, setup.backends);
    let created = c.start(Duration::from_secs(5))?;
    let mut out = vec![format!(
        "session {} with {}",
        created.session, created.brain
    )];
    // Without a request there is no task to wait for: one frame, then done.
    let until = Instant::now()
        + if a.text.is_some() {
            Duration::from_secs(a.seconds)
        } else {
            Duration::ZERO
        };
    let d = Drive {
        text: a.text.clone(),
        frame_interval: Duration::from_secs(1),
        until,
        end_on_task: true,
    };
    let ended = drive(&mut c, &d, |_| Ok(true))? || a.text.is_none();
    for r in &c.results {
        out.push(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.clone().unwrap_or_default()
        ));
    }
    out.extend(c.said.iter().map(|s| format!("say: {s}")));
    if !ended {
        out.push("timed out before the task ended".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_refused() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
        assert_eq!(
            parse_args(&s(&["--mode", "guide"])).unwrap().mode,
            Mode::Guide
        );
    }

    #[test]
    fn fake_setup_binds_private_mode_to_the_fake_target_on_a_real_display() {
        let a = parse_args(&s(&["--fake", "--private", "FixtureApp"])).unwrap();
        let setup = fake_setup(&a);
        assert_eq!(
            setup.scope,
            CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "FixtureApp".into()
            }
        );
        let a = parse_args(&s(&["--fake"])).unwrap();
        assert_eq!(
            fake_setup(&a).scope,
            CaptureScope::FullScreen { display: 1 }
        );
    }
}
