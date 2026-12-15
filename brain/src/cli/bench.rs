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
        FlagOverrides {
            provider: None,
            decider: None,
            max_turns: None,
            fps: None,
            stt: None,
            runs_dir: None,
        },
    )?;
    let display = crate::capture::displays::pick_display(cfg.display);
    let backend = crate::capture::backends::make_backend(
        &args.common.capture_backend,
        &cfg.exclude_bundle_ids,
    );
    let (display, mut backend) = match (display, backend) {
        (Ok(d), Ok(b)) => (d, b),
        (Err(e), _) | (_, Err(e)) => {
            let _ = writeln!(io.err, "capture unavailable: {e}");
            return Ok(2);
        }
    };
    let (mut grabs, mut encs, mut sizes) = (vec![], vec![], vec![]);
    let mut dims = (0, 0);
    for _ in 0..args.n.max(1) {
        let t0 = Instant::now();
        let img = match backend.grab(&display, cfg.max_edge as u32) {
            Ok(i) => i,
            Err(e) => {
                let _ = writeln!(io.err, "capture unavailable: {e}");
                return Ok(2);
            }
        };
        let t1 = Instant::now();
        let jpeg =
            crate::capture::gate::encode_jpeg(&img, cfg.jpeg_quality as u8).unwrap_or_default();
        grabs.push(t1.duration_since(t0).as_secs_f64() * 1000.0);
        encs.push(t1.elapsed().as_secs_f64() * 1000.0);
        sizes.push(jpeg.len());
        dims = img.dimensions();
    }
    let med = |mut xs: Vec<f64>| {
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        xs[xs.len() / 2]
    };
    sizes.sort();
    let _ = writeln!(
        io.out,
        "capture {}: {}x{}, grab median {:.1} ms, jpeg q{} median {:.1} ms, {} KB",
        backend.name(),
        dims.0,
        dims.1,
        med(grabs),
        cfg.jpeg_quality,
        med(encs),
        sizes[sizes.len() / 2] / 1024
    );
    if let Some(spec) = &args.provider {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        for _ in 0..args.provider_n {
            let _ = writeln!(
                io.out,
                "{spec}: {}",
                rt.block_on(super::doctor::ping(spec, &cfg))
            );
        }
    }
    Ok(0)
}

fn bench_live_cmd(args: &BenchArgs, io: &mut Io) -> i32 {
    let (rustfall, fixture) = default_paths(
        &repo_root(),
        args.rustfall.as_deref(),
        args.fixture.as_deref(),
    );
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
    let _ = writeln!(
        io.err,
        "rustfall bench live: the timed runs need the brain server, which is not ported to the Rust brain yet; use the Python brain"
    );
    2
}
