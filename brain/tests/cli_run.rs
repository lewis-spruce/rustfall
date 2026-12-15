//! `rustfall run` from the command line: live input is refused without the
//! stop tap on every OS, and dry-run output on the fake models is pinned by
//! golden files (an ignored test: it reads this Mac's screen).

use rustfall_brain::cli::{Io, run_cli};

fn run(args: &[&str]) -> (i32, String) {
    let dir = std::env::temp_dir().join(format!("rustfall-cli-run-{}", std::process::id()));
    let runs = dir.join("runs");
    let mut argv: Vec<String> = ["rustfall", "run"].iter().map(|s| s.to_string()).collect();
    argv.extend(args.iter().map(|s| s.to_string()));
    argv.extend(["--runs-dir".to_string(), runs.display().to_string()]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut input = |prompt: &str| -> Option<String> { panic!("asked {prompt:?} before refusing") };
    let code = run_cli(argv, &mut Io { out: &mut out, err: &mut err, input: &mut input });
    (code, String::from_utf8_lossy(&out).into_owned() + &String::from_utf8_lossy(&err))
}

/// The blocker: `--live --no-tap` (with or without `--no-confirm`) is refused
/// before the live prompt, capture or any input backend, on every OS.
#[test]
fn live_without_the_stop_tap_is_refused() {
    for extra in [&[][..], &["--no-confirm"][..], &["--yes-live", "--no-confirm"][..]] {
        let mut args = vec!["--live", "--no-tap", "--provider", "openai:gpt-4.1", "--text", "hi"];
        args.extend_from_slice(extra);
        let (code, out) = run(&args);
        assert_eq!(code, 2, "{out}");
        assert!(out.contains("refusing --live with --no-tap"), "{out}");
        assert!(!out.contains("LIVE"), "nothing live started: {out}");
    }
}

/// Timings, ids, paths and this machine's display geometry out; the plan,
/// the commands and the events in.
fn normalise(text: &str) -> String {
    let rules: &[(&str, &str)] = &[
        (r"(?m)^\[ *[0-9]+\.[0-9]+\]", "[T]"),
        (r"session [0-9]{8}-[0-9]{6}-[0-9a-f]{6}", "session SESSION"),
        (r"log: .*\.jsonl", "log: LOG"),
        (r"age [0-9]+ ms, [0-9]+x[0-9]+, [0-9]+ KB", "age N ms, WxH, N KB"),
        (r"(obs|net|inf|line|disp|total)=[0-9]+", "$1=N"),
        (r"\(local, [0-9]+ ms\)", "(local, N ms)"),
        (r"display [0-9]+ [0-9]+x[0-9]+ pt @[0-9.]+x", "display D WxH pt @Sx"),
        (r"\((-?[0-9]+\.[0-9]),(-?[0-9]+\.[0-9])\)", "(X,Y)"),
        (r"(?m)^capture: [0-9]+ grabs, [0-9]+ kept by change gate, .*$", "capture: N grabs, N kept by change gate, TIMINGS"),
        (r"(?m)^([0-9]+\.[0-9]+ .{30}).*$", "$1 TIMINGS"),
    ];
    let mut s = text.to_string();
    for (re, to) in rules {
        s = regex::Regex::new(re).unwrap().replace_all(&s, *to).into_owned();
    }
    s
}

/// `RUSTFALL_GOLDEN=1 cargo test -p rustfall-brain --test cli_run -- --ignored`
/// with the screen awake, Screen Recording and Input Monitoring granted.
/// Dry-run only: nothing is posted. `RUSTFALL_GOLDEN=write` rewrites the files.
#[test]
#[ignore = "reads this Mac's screen; set RUSTFALL_GOLDEN=1"]
fn dry_run_output_matches_the_golden_files() {
    let Ok(mode) = std::env::var("RUSTFALL_GOLDEN") else { return };
    for provider in ["demo", "fixture"] {
        // RUSTFALL_BIN: compare another build (e.g. the one before a refactor).
        let bin = std::env::var("RUSTFALL_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_rustfall").to_string());
        let out = std::process::Command::new(bin)
            .args(["run", "--provider", &format!("fake:{provider}"), "--decider", "local", "--text", "show me a dry run"])
            .current_dir(std::env::temp_dir())
            .output()
            .unwrap();
        let got = normalise(&format!("{}exit {}\n", String::from_utf8_lossy(&out.stdout), out.status.code().unwrap_or(-1)));
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/run-fake-{provider}.txt"));
        if mode == "write" {
            std::fs::write(&path, &got).unwrap();
        }
        assert_eq!(got, std::fs::read_to_string(&path).unwrap(), "{}", path.display());
    }
}
