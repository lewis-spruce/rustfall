//! `rustfall run`: the agent loop on this computer. Dry-run by default.

use std::path::PathBuf;
use std::sync::Arc;

use super::{FlagOverrides, Io, RunArgs, config_from_args, vendor_has_key};
use crate::act::executor::{CommandSink, Executor};
use crate::act::interrupt::UserInputMonitor;
use crate::brain::{Brain, BrainConfig, printer, timing_table};
use crate::capture::backends::make_backend;
use crate::capture::capturer::Capturer;
use crate::capture::displays::{cursor_position, pick_display};
use crate::capture::gate::ChangeGate;
use crate::capture::ring::{FrameRing, FrameSource};
use crate::clock::SessionClock;
use crate::config::{Config, ConfigError, split_spec};
use crate::decide::get_decider;
use crate::pyfmt::{J, py_g};
use crate::safety::gate::{SafetyGate, terminal_confirm};
use crate::safety::killswitch::KillSwitch;
use crate::tasks::TaskStore;
use crate::telemetry::Telemetry;

pub fn cmd_run(args: &RunArgs, io: &mut Io) -> Result<i32, ConfigError> {
    let mut cfg = config_from_args(
        &args.common,
        FlagOverrides {
            provider: args.provider.as_deref(),
            decider: args.decider.as_deref(),
            max_turns: args.max_turns,
            fps: args.fps,
            stt: args.stt.as_deref(),
            runs_dir: args.runs_dir.as_deref(),
        },
    )?;
    if args.live {
        if split_spec(&cfg.provider).0 == "fake" {
            let _ = writeln!(
                io.out,
                "refusing --live: {} is a scripted model that does not look at the screen, so it runs in dry-run only. \
                 Pick a real model for --live.",
                cfg.provider
            );
            return Ok(2);
        }
        if args.no_tap {
            // The tap is the only way to stop live input (Esc twice) and to pause it.
            let _ = writeln!(io.out, "refusing --live with --no-tap: live input needs the Esc-twice stop tap. Remove --no-tap.");
            return Ok(2);
        }
        cfg.dry_run = false;
        if !args.yes_live {
            let _ = writeln!(io.out, "LIVE mode moves your mouse and types on this computer. Esc twice stops it.");
            let _ = io.out.flush();
            match (io.input)("Type 'live' to continue: ") {
                None => {
                    let _ = writeln!(io.out, "aborted: no terminal to type the confirmation in; use --yes-live to skip it");
                    return Ok(2);
                }
                Some(answer) if answer.trim() != "live" => {
                    let _ = writeln!(io.out, "aborted");
                    return Ok(2);
                }
                Some(_) => {}
            }
        }
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    Ok(rt.block_on(async {
        let code = run_async(args, cfg).await;
        crate::providers::chatgpt::close_all().await; // stop any Codex app-server we started
        code
    }))
}

async fn run_async(args: &RunArgs, cfg: Config) -> i32 {
    let live = args.live;
    let clock = SessionClock::new();
    let out = printer(clock);
    let tele = match Telemetry::new(&cfg.runs_dir, clock, None, true) {
        Ok(t) => Arc::new(t),
        Err(e) => {
            out(&format!("cannot write the run log in {}: {}", cfg.runs_dir, e.message));
            return 2;
        }
    };
    let mode = if live { "LIVE" } else { "dry-run (nothing is injected)" };
    out(&format!("rustfall {} | mode={mode} | session {}", crate::VERSION, tele.session_id));

    let provider = match crate::providers::get_provider(&cfg.provider, &cfg) {
        Ok(p) => p,
        Err(e) => {
            out(&format!("provider error: {}", e.described()));
            return 2;
        }
    };
    let mut decider_spec = cfg.decider.clone();
    if !vendor_has_key(&cfg, &decider_spec) {
        out(&format!("decider {decider_spec}: key missing, using offline 'local' decider"));
        decider_spec = "local".into();
    }
    let decider = match get_decider(&decider_spec, &cfg) {
        Ok(d) => d,
        Err(e) => {
            out(&format!("decider error: {}", e.described()));
            return 2;
        }
    };
    out(&format!("provider={} decider={}", provider.name(), decider.name()));
    let mut config = J::obj();
    if let J::Obj(items) = cfg.public_dict() {
        for (k, v) in items {
            if k != "key_envs" && k != "base_urls" {
                config.set(&k, v);
            }
        }
    }
    tele.event(
        "session",
        J::obj()
            .with("version", crate::VERSION)
            .with("live", live)
            .with("provider", provider.name())
            .with("decider", decider_spec.as_str())
            .with("config", config),
    );

    let setup =
        pick_display(cfg.display).and_then(|d| Ok((d, make_backend(&args.common.capture_backend, &cfg.exclude_bundle_ids)?)));
    let (display, backend) = match setup {
        Ok(v) => v,
        Err(e) => {
            out(&format!("capture unavailable: {}", e.message));
            tele.close();
            return 2;
        }
    };
    let ring = Arc::new(FrameRing::new(cfg.ring_size.max(1) as usize));
    let backend_name = backend.name().to_string();
    let mut capturer = Capturer::new(
        backend,
        display,
        clock,
        ring.clone(),
        cfg.fps,
        cfg.max_edge.max(1) as u32,
        cfg.jpeg_quality.clamp(1, 100) as u8,
        ChangeGate::new(cfg.change_threshold, cfg.heartbeat_s),
    );
    let unit = if cfg!(windows) { "px" } else { "pt" };
    out(&format!(
        "capture: {backend_name} display {} {:.0}x{:.0} {unit} @{}x, <= {} px, {} fps max, change-gated",
        display.display_id,
        display.width_pt,
        display.height_pt,
        py_g(display.scale),
        cfg.max_edge,
        py_g(cfg.fps)
    ));
    capturer.start();

    let killswitch = Arc::new(KillSwitch::default());
    let exec_backend = match crate::act::make_input_backend(live) {
        Ok(b) => b,
        Err(e) => {
            out(&format!("input unavailable: {}", e.message));
            capturer.stop();
            tele.close();
            return 2;
        }
    };
    let executor = Arc::new(Executor::new(exec_backend, clock, Some(killswitch.clone()), live));
    let mut gate = SafetyGate::new(Some(decider.clone()));
    gate.threshold = cfg.risk_threshold;
    gate.timeout_s = cfg.risk_timeout_s;
    gate.mode = cfg.risk_check.clone();
    gate.confirm = Some(terminal_confirm());
    gate.live = live;
    gate.confirmations = cfg.confirmations && !args.no_confirm;
    let tasks = match TaskStore::open(PathBuf::from(&cfg.data_dir).join("tasks.sqlite"), &tele.session_id) {
        Ok(t) => Arc::new(t),
        Err(e) => {
            out(&format!("task store unavailable: {}", e.message));
            capturer.stop();
            tele.close();
            return 2;
        }
    };
    let brain_cfg = BrainConfig {
        max_turns: cfg.max_turns,
        max_seconds: cfg.max_seconds,
        max_tokens: cfg.max_tokens.max(1) as u32,
        frames_per_turn: cfg.frames_per_turn.max(1) as usize,
        app_response_timeout_s: cfg.app_response_timeout_s,
        coordinate_space: cfg.coordinate_space.clone(),
        dry_run: !live,
        show_events: !args.quiet,
        ..BrainConfig::default()
    };
    let frames: Arc<dyn FrameSource> = ring.clone();
    let sink: Arc<dyn CommandSink> = executor.clone();
    let mut brain = match Brain::new(provider, Some(decider.clone()), frames, sink, Arc::new(gate), clock, brain_cfg) {
        Ok(b) => b,
        Err(e) => {
            out(&format!("error: {}", e.message));
            capturer.stop();
            tele.close();
            return 2;
        }
    };
    brain.telemetry = Some(tele.clone());
    brain.tasks = tasks;
    brain.killswitch = killswitch.clone();
    brain.print = out.clone();
    brain.cursor = Some(Arc::new(|| cursor_position().ok()));
    if !cfg!(windows) {
        brain.ax_chain = Some(Arc::new(|x, y| crate::act::ax::element_chain(x, y, 4)));
    }
    let brain_cell: Arc<std::sync::OnceLock<Arc<Brain>>> = Arc::new(std::sync::OnceLock::new());
    let mut monitor = None;
    if !args.no_tap {
        let on_input: Option<crate::act::interrupt::InputCallback> = if live {
            let cell = brain_cell.clone();
            Some(Arc::new(move |kind: &str| {
                if let Some(b) = cell.get() {
                    b.interrupt(&format!("user {kind}"));
                }
            }))
        } else {
            None
        };
        let o2 = out.clone();
        let m = UserInputMonitor::new(killswitch.clone(), on_input, Some(Arc::new(move || o2("KILL SWITCH: Esc x2, stopping"))));
        m.start();
        let m2 = m.clone();
        brain.user_idle = Some(Arc::new(move || m2.idle_for()));
        if let Some(err) = m.error() {
            out(&format!("warning: {err}; Esc x2 and user-input interruption are OFF"));
            if live {
                out("refusing --live without the input monitor");
                m.stop();
                capturer.stop();
                tele.close();
                return 2;
            }
        } else {
            let tail = if live { "; your input pauses the agent" } else { "" };
            out(&format!("input tap on: Esc twice within 1 s stops everything{tail}"));
        }
        monitor = Some(m);
    }
    let brain = Arc::new(brain);
    let _ = brain_cell.set(brain.clone());

    let stop_early = |capturer: &mut Capturer, code: i32| {
        capturer.stop();
        if let Some(m) = &monitor {
            m.stop();
        }
        code
    };
    let mut task_text = args.text.clone();
    let mut _voice_worker = None;
    if args.voice || args.voice_file.is_some() {
        let sink: Arc<dyn crate::audio::voice::VoiceSink> = brain.clone();
        match crate::audio::voice::start_voice(args.voice_file.as_deref(), &cfg, Some(decider.clone()), sink, out.clone()).await {
            Err(e) => {
                out(&format!("voice input unavailable: {e}"));
                return stop_early(&mut capturer, 2);
            }
            Ok((None, _)) => {
                out("no utterance addressed to the agent; nothing to do");
                return stop_early(&mut capturer, 1);
            }
            Ok((text, worker)) => {
                task_text = text;
                _voice_worker = Some(worker); // stops the audio worker when the run ends
            }
        }
    }
    let Some(task_text) = task_text.filter(|t| !t.is_empty()) else {
        out("nothing to do: pass --text or --voice/--voice-file");
        return stop_early(&mut capturer, 2);
    };
    out(&format!("task: {task_text}"));
    let result = tokio::select! {
        r = brain.run(&task_text) => Some(r),
        _ = tokio::signal::ctrl_c() => None,
    };
    executor.release_all();
    capturer.stop();
    if let Some(m) = &monitor {
        m.stop();
    }
    let Some(result) = result else {
        killswitch.trigger("Ctrl+C");
        println!("\nstopped (Ctrl+C); held keys released");
        return 130;
    };

    if result.status == "unverified" {
        out(&format!(
            "result: unverified after {} turn(s), {} command(s); model claimed: {}",
            result.turns, result.commands, result.summary
        ));
        out(&format!("  why: {}", result.error.clone().unwrap_or_else(|| "None".into())));
    } else {
        let summary = if result.summary.is_empty() { String::new() } else { format!(": {}", result.summary) };
        let error = result.error.as_ref().map(|e| format!(" [{e}]")).unwrap_or_default();
        out(&format!("result: {} after {} turn(s), {} command(s){summary}{error}", result.status, result.turns, result.commands));
    }
    println!(
        "\nPer-action clocks (ms): obs=observation net=transport inf=inference line=writing the line disp=dispatch app=app \
         response fb=feedback"
    );
    println!("{}", timing_table(&result.timings));
    let cs = capturer.stats();
    let errors = if cs.errors > 0 {
        format!(", errors {} ({})", cs.errors, capturer.last_error().unwrap_or_else(|| "None".into()))
    } else {
        String::new()
    };
    println!(
        "\ncapture: {} grabs, {} kept by change gate, last grab {} ms, encode {} ms{errors}",
        cs.grabs,
        cs.kept,
        crate::pyfmt::py_float_repr(cs.grab_ms),
        crate::pyfmt::py_float_repr(cs.encode_ms)
    );
    if let Some(p) = &tele.path {
        println!("log: {}", p.display());
    }
    tele.close();
    let ok = result.status == "done" || result.status == "max_turns" || (!live && result.status == "unverified");
    if ok { 0 } else { 1 }
}
