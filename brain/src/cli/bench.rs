//! `rustfall bench [capture|live]`: capture and provider latency, or Live
//! mode vs the planner loop on FixtureApp.

use std::path::PathBuf;
use std::time::Instant;

use super::{BenchArgs, FlagOverrides, Io, config_from_args};
use crate::bench_live::{self, Bench, REQUEST, default_paths, read_wav, repo_root, voiced_span};
use crate::config::ConfigError;

pub fn cmd_bench(args: &BenchArgs, io: &mut Io) -> Result<i32, ConfigError> {
    if args.target == "live" {
        if cfg!(windows) {
            let _ = writeln!(io.err, "bench live requires the macOS app");
            return Ok(2);
        }
        return Ok(bench_live_cmd(args, io));
    }
    let cfg = config_from_args(
        &args.common,
        FlagOverrides { provider: None, decider: None, max_turns: None, fps: None, stt: None, runs_dir: None },
    )?;
    let grabber = crate::host::pick_display(cfg.display).and_then(|d| {
        crate::host::check_capture(&args.common.capture_backend, &cfg.exclude_bundle_ids)?;
        crate::host::screen_grabber(d, crate::host::CaptureSettings::from_config(&cfg))
    });
    let mut grabber = match grabber {
        Ok(g) => g,
        Err(e) => {
            let _ = writeln!(io.err, "capture unavailable: {e}");
            return Ok(2);
        }
    };
    let (mut grabs, mut sizes) = (vec![], vec![]);
    let mut dims = (0, 0);
    for _ in 0..args.n.max(1) {
        let t0 = Instant::now();
        let g = match grabber.grab() {
            Ok(g) => g,
            Err(e) => {
                let _ = writeln!(io.err, "capture unavailable: {e}");
                return Ok(2);
            }
        };
        grabs.push(t0.elapsed().as_secs_f64() * 1000.0);
        sizes.push(g.jpeg.len());
        dims = (g.width, g.height);
    }
    grabs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    sizes.sort();
    let _ = writeln!(
        io.out,
        "capture {}: {}x{}, grab + jpeg q{} median {:.1} ms, {} KB",
        crate::host::CAPTURE_BACKEND,
        dims.0,
        dims.1,
        cfg.jpeg_quality,
        grabs[grabs.len() / 2],
        sizes[sizes.len() / 2] / 1024
    );
    if let Some(spec) = &args.provider {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        for _ in 0..args.provider_n {
            let _ = writeln!(io.out, "{spec}: {}", rt.block_on(super::doctor::ping(spec, &cfg)));
        }
    }
    Ok(0)
}

fn bench_live_cmd(args: &BenchArgs, io: &mut Io) -> i32 {
    let (rustfall, fixture) = default_paths(&repo_root(), args.rustfall.as_deref(), args.fixture.as_deref());
    for p in [&rustfall, &fixture] {
        if !p.exists() {
            let _ = writeln!(
                io.out,
                "missing {}: build with `RUSTFALL_CONFIG=debug clients/macos-app/scripts/bundle.sh`",
                p.display()
            );
            return 2;
        }
    }
    let out_dir = match &args.out_dir {
        Some(d) => PathBuf::from(d),
        None => std::env::temp_dir().join(format!("rustfall-bench-{}", std::process::id())),
    };
    let _ = std::fs::create_dir_all(&out_dir);
    let wav = match &args.wav {
        Some(w) => PathBuf::from(w),
        None => match bench_live::make_wav(REQUEST, &out_dir.join("request.wav")) {
            Ok(p) => p,
            Err(e) => {
                let _ = writeln!(io.err, "error: {e}");
                return 2;
            }
        },
    };
    let (pcm, rate) = match read_wav(&wav) {
        Ok(x) => x,
        Err(e) => {
            let _ = writeln!(io.err, "error: {e}");
            return 2;
        }
    };
    let span = voiced_span(&pcm, rate, -40.0);
    let _ = writeln!(
        io.out,
        "request: {} ({:.2} s, voiced {:.2}-{:.2} s)",
        wav.display(),
        pcm.len() as f64 / 2.0 / rate as f64,
        span.0,
        span.1
    );
    let _bench = Bench::new(rustfall, fixture, out_dir);
    // The timed runs drive an in-process server session (crate::server).
    let _ = writeln!(io.err, "rustfall bench live: the timed runs are not implemented yet");
    2
}
