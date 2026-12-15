//! Port of tests/test_bench_live.py and tests/test_bench_client.py (no Mac,
//! capture or input: the native client is a stub runner or a shell script),
//! plus tests/test_doctor_local_servers.py over MockTransport.

mod common_safety;

use std::sync::{Arc, Mutex};

use common_safety::tmp_dir;
use rustfall_brain::bench_live::{
    self, Bench, EXPECT_SEARCH, Runner, default_paths, parse_wav, voiced_span,
};
use rustfall_brain::cli::doctor::local_servers;
use rustfall_brain::commands::{Parsed, parse_all};
use rustfall_brain::config::Config;
use rustfall_brain::env::MapEnv;
use rustfall_brain::providers::http::MockTransport;

type Calls = Arc<Mutex<Vec<Vec<String>>>>;

/// A stub runner: `answer(argv after the binary)` -> (code, stdout).
fn runner(answer: impl Fn(&[String]) -> (i32, String) + Send + Sync + 'static) -> (Runner, Calls) {
    let calls: Calls = Arc::default();
    let c2 = calls.clone();
    let r: Runner = Arc::new(move |argv: Vec<String>| {
        let rest = argv[1..].to_vec();
        c2.lock().unwrap().push(rest.clone());
        let out = answer(&rest);
        Box::pin(async move { out })
    });
    (r, calls)
}

fn bench(r: Runner) -> Bench {
    let d = tmp_dir("bench");
    let mut b = Bench::new(d.join("rustfall"), d.join("fixture"), d);
    b.runner = r;
    b.skip_fixture_up = true;
    b.poll_s = 0.0;
    b
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> &'a str {
    &args[args.iter().position(|a| a == flag).unwrap() + 1]
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_uses_target_crop_only_for_scripts() {
    let (r, calls) = runner(|args| match args[0].as_str() {
        "locate" => {
            let in_app = args.iter().any(|a| a == "--in-app-frame");
            let out = match (arg_after(args, "--id"), in_app) {
                ("search-field", false) => "1000 565",
                ("search-field", true) => "42 54",
                ("result-2", false) => "940 623",
                _ => "28 151",
            };
            (0, out.into())
        }
        "read" => {
            assert_eq!(args[1..], ["--app", "FixtureApp", "--id", "result-label"]);
            (0, EXPECT_SEARCH.into())
        }
        _ => (0, String::new()),
    });
    let scripts = bench(r).calibrate().await.unwrap();
    let calls = calls.lock().unwrap().clone();
    // The preparatory local operation still uses display pixels.
    let acts: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "act").collect();
    assert_eq!(
        acts,
        [&vec![
            "act",
            "--mode",
            "background",
            "--app",
            "FixtureApp",
            "click 1000 565",
            "type \"Jev\"",
            "press enter"
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>()]
    );
    assert!(
        calls
            .iter()
            .filter(|c| c[0] == "locate")
            .all(|c| c[1..3] == ["--app", "FixtureApp"])
    );
    let turns: Vec<Vec<Parsed>> = scripts
        .iter()
        .map(|s| parse_all(s, Some(436), Some(356), "pixels", None).unwrap())
        .collect();
    assert!(
        turns
            .iter()
            .flatten()
            .all(|p| matches!(p, Parsed::Command(_)))
    );
    assert_eq!(
        turns
            .iter()
            .map(|t| t[0].raw().to_string())
            .collect::<Vec<_>>(),
        ["click 42 54", "click 28 151"]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_does_not_act_without_valid_lookup() {
    for (output, code) in [("", 1), ("not coords", 0), ("11 23", 1)] {
        let (r, calls) = runner(move |_| (code, output.to_string()));
        let e = bench(r).calibrate().await.unwrap_err();
        assert!(e.message.contains("calibration failed"), "{e:?}");
        assert!(!calls.lock().unwrap().iter().any(|c| c[0] == "act"));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_reports_failed_fixture_preparation() {
    let (r, calls) = runner(|args| {
        if args[0] == "locate" {
            (0, "1000 565".into())
        } else {
            (1, String::new())
        }
    });
    let e = bench(r).calibrate().await.unwrap_err();
    assert!(e.message.contains("could not prepare FixtureApp"));
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c[0].clone())
            .collect::<Vec<_>>(),
        ["locate", "act"]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn calibration_requires_fixture_readback_even_after_zero_exit() {
    let (r, calls) = runner(|args| match args[0].as_str() {
        "locate" => (0, "1000 565".into()),
        // The native act prints individual command failures but exits zero.
        "act" => (0, "  FAIL press enter  via=ax error=not handled".into()),
        _ => (0, "No search yet".into()),
    });
    let e = bench(r).calibrate().await.unwrap_err();
    assert!(e.message.contains("FixtureApp did not show"));
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c[0].clone())
            .collect::<Vec<_>>(),
        ["locate", "act", "read"]
    );
}

#[test]
fn bench_picks_bundled_native_client_or_override() {
    let root = std::path::Path::new("repo");
    assert_eq!(
        default_paths(root, None, None),
        (
            root.join("clients/macos-app/build/rustfall-macos"),
            root.join("clients/macos-app/build/FixtureApp.app")
        )
    );
    assert_eq!(
        default_paths(root, Some("chosen-client"), None).0,
        std::path::PathBuf::from("chosen-client")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn client_up_reaps_the_child_when_it_never_connects() {
    let d = tmp_dir("bench-client");
    let fake = d.join("rustfall");
    std::fs::write(&fake, "#!/bin/sh\nexit 3\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut b = Bench::new(fake, d.clone(), d.clone());
    b.poll_s = 0.0;
    let e = b
        .client_up("ws://127.0.0.1:9", &d.join("client.log"), || false)
        .await
        .unwrap_err();
    assert_eq!(e.kind, "RuntimeError");
    assert!(e.message.contains("did not connect"));
}

#[test]
fn wav_and_voiced_span() {
    let rate = 24000u32;
    let mut pcm = vec![0u8; rate as usize]; // 0.5 s silence
    pcm.extend(
        (0..rate / 2).flat_map(|i| (((i as f64 * 0.05).sin() * 8000.0) as i16).to_le_bytes()),
    );
    let mut wav = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
    wav.extend(16u32.to_le_bytes());
    wav.extend([1, 0, 1, 0]);
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 2).to_le_bytes());
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend((pcm.len() as u32).to_le_bytes());
    wav.extend(&pcm);
    let (got, r) = parse_wav(&wav).unwrap();
    assert_eq!((got.len(), r), (pcm.len(), rate));
    let (start, end) = voiced_span(&got, r, -40.0);
    assert!(
        (start - 0.5).abs() < 0.03 && (end - 1.0).abs() < 0.03,
        "{start} {end}"
    );
    assert_eq!(bench_live::fmt(None, 0), "-");
    assert!((bench_live::decision_cost(1, 1) - 1900.0 * 0.10 / 1e6).abs() < 1e-15);
}

// ------------------------------------------------------- doctor local servers

fn port(url: &str) -> u16 {
    url.rsplit(':')
        .next()
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn local_servers_requires_200_openai_json() {
    let cfg = Config::with_env(MapEnv::new(&[("HTTP_PROXY", "http://127.0.0.1:9")]).arc());
    let local = MockTransport::new(|r| match port(&r.url) {
        11434 => (
            200,
            br#"{"object": "list", "data": [{"id": "llama3"}]}"#.to_vec(),
        ),
        1234 => (403, b"proxy denied".to_vec()),
        8000 => (200, b"<html>not an openai server</html>".to_vec()),
        p => panic!("unexpected port {p}"),
    });
    let remote = MockTransport::new(|_| panic!("loopback servers must not use the proxied client"));
    let status: std::collections::HashMap<String, String> = local_servers(&cfg, local, remote)
        .await
        .into_iter()
        .collect();
    assert_eq!(
        status["ollama"],
        format!(
            "reachable at {} (1 models)",
            cfg.base_url("ollama").unwrap()
        )
    );
    assert_eq!(
        status["lmstudio"],
        format!("HTTP 403 ({})", cfg.base_url("lmstudio").unwrap())
    );
    assert_eq!(
        status["vllm"],
        format!("unexpected response ({})", cfg.base_url("vllm").unwrap())
    );
}

#[tokio::test(flavor = "current_thread")]
async fn local_servers_unavailable_is_not_reachable() {
    let cfg = Config::with_env(MapEnv::new(&[]).arc());
    let local = MockTransport::new(|_| (503, b"Service Unavailable".to_vec()));
    let remote = MockTransport::new(|_| (503, b"Service Unavailable".to_vec()));
    let status = local_servers(&cfg, local.clone(), remote).await;
    assert_eq!(local.seen().len(), 3);
    assert!(status.iter().all(|(_, m)| !m.starts_with("reachable")));
}
