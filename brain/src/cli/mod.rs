//! freefall run | doctor | replay. `serve`, `bench` and `mcp` are not ported yet.

pub mod doctor;
pub mod replay;
pub mod run;

use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::config::{CVal, Config, ConfigError, Overrides, load_config, split_spec};

/// Output streams and the confirmation prompt, injectable for tests.
pub struct Io<'a> {
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    /// Print a prompt and read one line; None = no terminal (EOF).
    pub input: &'a mut dyn FnMut(&str) -> Option<String>,
}

#[derive(Parser, Debug)]
#[command(name = "freefall", about = "Voice-and-screen computer-use agent for macOS and Windows", version = None, disable_version_flag = true)]
pub struct Cli {
    /// show the version and exit
    #[arg(long = "version")]
    pub version: bool,
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct Common {
    /// TOML config path
    #[arg(long)]
    pub config: Option<PathBuf>,
    /// read VENDOR's key from env var ENV (e.g. anthropic=MY_CLAUDE_KEY)
    #[arg(long = "key-env", value_name = "VENDOR=ENV")]
    pub key_env: Vec<String>,
    /// 0 = display under cursor (default), N = Nth display
    #[arg(long)]
    pub display: Option<i64>,
    /// hide an app from capture (macOS only)
    #[arg(long = "exclude-app", value_name = "BUNDLE_ID")]
    pub exclude_app: Vec<String>,
    #[arg(long = "capture-backend", default_value = "auto", value_parser = ["auto", "sck", "mss"])]
    pub capture_backend: String,
}

#[derive(Args, Debug, Clone, Default)]
pub struct RunArgs {
    #[command(flatten)]
    pub common: Common,
    /// vendor:model, e.g. openrouter:google/gemini-3.1-flash-lite
    #[arg(long)]
    pub provider: Option<String>,
    /// local | openai:gpt-6-luna | structured:<provider> | jev
    #[arg(long)]
    pub decider: Option<String>,
    /// task text
    #[arg(long)]
    pub text: Option<String>,
    /// listen on the microphone (not ported yet)
    #[arg(long)]
    pub voice: bool,
    /// use a 16-bit WAV file as the microphone (not ported yet)
    #[arg(long = "voice-file")]
    pub voice_file: Option<String>,
    /// speech-to-text spec
    #[arg(long)]
    pub stt: Option<String>,
    /// print commands, inject nothing (default)
    #[arg(long = "dry-run", conflicts_with = "live")]
    pub dry_run: bool,
    /// inject real input
    #[arg(long)]
    pub live: bool,
    /// skip the interactive live-mode confirmation
    #[arg(long = "yes-live")]
    pub yes_live: bool,
    #[arg(long = "max-turns")]
    pub max_turns: Option<i64>,
    #[arg(long)]
    pub fps: Option<f64>,
    #[arg(long = "runs-dir")]
    pub runs_dir: Option<String>,
    /// disable the input monitor
    #[arg(long = "no-tap")]
    pub no_tap: bool,
    /// never ask before risky actions (deny rules still hold)
    #[arg(long = "no-confirm")]
    pub no_confirm: bool,
    /// hide mapped OS events
    #[arg(long)]
    pub quiet: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct DoctorArgs {
    #[command(flatten)]
    pub common: Common,
    /// send a tiny request to each provider with a key
    #[arg(long)]
    pub ping: bool,
    /// provider spec to ping (repeatable)
    #[arg(long = "ping-spec")]
    pub ping_spec: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct ReplayArgs {
    /// run file or runs/ directory (latest)
    #[arg(default_value = "runs")]
    pub run: PathBuf,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// run the agent loop
    Run(RunArgs),
    /// check permissions, keys and providers
    Doctor(DoctorArgs),
    /// print a recorded run (JSONL) with its timing table
    Replay(ReplayArgs),
    /// measure capture and provider latency (not ported yet)
    Bench {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    /// listen for v1 app sessions (not ported yet)
    Serve {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    /// expose local brain tools over stdio or HTTP (not ported yet)
    Mcp {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
}

fn apply_key_envs(cfg: &mut Config, pairs: &[String]) -> Result<(), ConfigError> {
    for pair in pairs {
        match pair.split_once('=') {
            Some((vendor, env)) if !env.is_empty() => cfg.set_key_env(&vendor.trim().to_lowercase(), env.trim()),
            _ => return Err(ConfigError(format!("--key-env expects VENDOR=ENV_NAME, got '{pair}'"))),
        }
    }
    Ok(())
}

pub struct FlagOverrides<'a> {
    pub provider: Option<&'a str>,
    pub decider: Option<&'a str>,
    pub max_turns: Option<i64>,
    pub fps: Option<f64>,
    pub stt: Option<&'a str>,
    pub runs_dir: Option<&'a str>,
}

pub fn config_from_args(common: &Common, f: FlagOverrides) -> Result<Config, ConfigError> {
    let s = |v: Option<&str>| v.map(|x| CVal::Str(x.to_string()));
    let mut o = Overrides::default();
    o.set("provider", s(f.provider));
    o.set("decider", s(f.decider));
    o.set("max_turns", f.max_turns.map(CVal::Int));
    o.set("fps", f.fps.map(CVal::Float));
    o.set("display", common.display.map(CVal::Int));
    o.set("stt", s(f.stt));
    o.set("runs_dir", s(f.runs_dir));
    let mut cfg = load_config(common.config.as_deref(), &o)?;
    cfg.exclude_bundle_ids.extend(common.exclude_app.iter().cloned());
    apply_key_envs(&mut cfg, &common.key_env)?;
    Ok(cfg)
}

/// The vendor whose key a spec needs (None = no key needed).
pub fn key_vendor(spec: &str) -> Option<String> {
    let (vendor, rest) = split_spec(spec);
    if ["local", "heuristic", "none", "fake", "ollama", "lmstudio", "vllm", "openai-compatible", "chatgpt", "codex"]
        .contains(&vendor.as_str())
    {
        return None;
    }
    if vendor == "structured" {
        return key_vendor(&rest);
    }
    if (vendor == "jev" || vendor == "typesafe") && rest.starts_with("openrouter:") {
        return Some("openrouter".into());
    }
    let mapped = match vendor.as_str() {
        "openai-decisions" | "decisions" => "openai",
        "jev" => "typesafe",
        "claude" => "anthropic",
        "google" | "gemini-live" | "gemini-computer-use" => "gemini",
        "openai-realtime" | "realtime" => "openai",
        v => v,
    };
    Some(mapped.to_string())
}

pub fn vendor_has_key(cfg: &Config, spec: &str) -> bool {
    match key_vendor(spec) {
        None => true,
        Some(v) => cfg.api_key(&v).is_some(),
    }
}

/// Parse and run; returns the process exit code.
pub fn run_cli(argv: Vec<String>, io: &mut Io) -> i32 {
    let cli = match Cli::try_parse_from(&argv) {
        Ok(c) => c,
        Err(e) => {
            let code = if e.use_stderr() { 2 } else { 0 };
            let text = e.render().to_string();
            if e.use_stderr() {
                let _ = write!(io.err, "{text}");
            } else {
                let _ = write!(io.out, "{text}");
            }
            return code;
        }
    };
    if cli.version {
        let _ = writeln!(io.out, "freefall {}", crate::VERSION);
        return 0;
    }
    let result = match cli.cmd {
        None => {
            let _ = writeln!(io.err, "freefall: error: the following arguments are required: cmd");
            return 2;
        }
        Some(Cmd::Run(a)) => run::cmd_run(&a, io),
        Some(Cmd::Doctor(a)) => doctor::cmd_doctor(&a, io),
        Some(Cmd::Replay(a)) => Ok(replay::cmd_replay(&a.run, io)),
        Some(Cmd::Bench { .. }) => Ok(not_ported("bench", io)),
        Some(Cmd::Serve { .. }) => Ok(not_ported("serve", io)),
        Some(Cmd::Mcp { .. }) => Ok(not_ported("mcp", io)),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(io.err, "error: {e}");
            2
        }
    }
}

fn not_ported(what: &str, io: &mut Io) -> i32 {
    let _ = writeln!(io.err, "freefall {what}: not yet ported to the Rust brain; use the Python brain for now");
    2
}

/// Entry point with the real terminal.
pub fn main(argv: Vec<String>) -> i32 {
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let mut input = |prompt: &str| -> Option<String> {
        print!("{prompt}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
        }
    };
    let mut io = Io { out: &mut out, err: &mut err, input: &mut input };
    run_cli(argv, &mut io)
}

#[cfg(test)]
pub(crate) mod testio {
    use super::*;

    /// Run the CLI with captured output; `answer` feeds the prompt (None = EOF).
    pub fn run(args: &[&str], answer: Option<&str>) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let answer = answer.map(str::to_string);
        let mut input = move |_p: &str| answer.clone();
        let mut argv = vec!["freefall".to_string()];
        argv.extend(args.iter().map(|s| s.to_string()));
        let code = {
            let mut io = Io { out: &mut out, err: &mut err, input: &mut input };
            run_cli(argv, &mut io)
        };
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::testio::run;

    #[test]
    fn version_flag() {
        let (code, out, _) = run(&["--version"], None);
        assert_eq!((code, out.as_str()), (0, "freefall 0.1.0\n"));
    }

    #[test]
    fn serve_and_bench_are_not_ported() {
        for cmd in ["serve", "bench", "mcp"] {
            let (code, _, err) = run(&[cmd, "--port", "1"], None);
            assert_eq!(code, 2);
            assert!(err.contains("not yet ported"), "{err}");
        }
    }

    #[test]
    fn cli_refuses_live_with_scripted_model() {
        let (code, out, _) = run(&["run", "--live", "--yes-live", "--provider", "fake:demo", "--text", "hi", "--no-tap"], None);
        assert_eq!(code, 2);
        assert!(out.contains("dry-run only"));
    }

    #[test]
    fn cli_live_without_a_terminal_aborts_cleanly() {
        let (code, out, _) = run(&["run", "--live", "--provider", "openai:gpt-test", "--text", "hi", "--no-tap"], None);
        assert_eq!(code, 2);
        assert!(out.contains("no terminal"), "{out}");
    }

    #[test]
    fn cli_live_needs_the_typed_word() {
        let (code, out, _) = run(&["run", "--live", "--provider", "openai:gpt-test", "--text", "hi", "--no-tap"], Some("yes"));
        assert_eq!(code, 2);
        assert!(out.contains("aborted"), "{out}");
    }
}
