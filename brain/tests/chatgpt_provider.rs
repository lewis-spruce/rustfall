//! Port of tests/test_chatgpt_provider.py: the `chatgpt:` provider (the
//! user's own Codex CLI in app-server mode).
//!
//! Never runs the real Codex CLI or a model. Unit tests use an in-memory
//! transport; integration tests start tests/codex_stub.py as the "Codex CLI"
//! (a real child process speaking the app-server protocol over stdio). The
//! end-to-end Hub case lives with the server tests.

mod common_safety;

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use common_safety::tmp_dir;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use rustfall_brain::cli::doctor::chatgpt_plan_check_with;
use rustfall_brain::cli::key_vendor;
use rustfall_brain::config::Config;
use rustfall_brain::env::MapEnv;
use rustfall_brain::error::Error;
use rustfall_brain::providers::base::{Provider, StreamRequest};
use rustfall_brain::providers::chatgpt::{self, ChatGPTProvider, RpcTransport, RunOut, TransportFactory};
use rustfall_brain::providers::get_provider;
use rustfall_brain::types::{Frame, Message};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

/// The app-server registry is process-wide: one test at a time drives it.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn msgs() -> Vec<Message> {
    vec![Message::system("SYSTEM PROMPT"), Message::user("Task: open a new Safari tab")]
}

fn frame() -> Frame {
    Frame::new(b"\xff\xd8jpeg".to_vec(), 64, 40, 0.0)
}

/// The Codex stub (`codex_stub.py`, next to this file) runs on the system
/// python3; stub-process tests skip with a message when there is none.
fn python() -> Option<PathBuf> {
    [PathBuf::from("/usr/bin/python3"), PathBuf::from("/opt/homebrew/bin/python3")].into_iter().find(|p| p.exists())
}

/// A `codex` executable that is the stub, plus its JSONL log. Codex gets a
/// trimmed environment, so the stub's settings travel in a file.
struct Codex {
    exe: String,
    log: PathBuf,
    settings: PathBuf,
    home: PathBuf,
}

impl Codex {
    fn new() -> Option<Codex> {
        let py = python()?;
        let home = tmp_dir("codex");
        let exe = home.join("bin/codex");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let settings = home.join("stub-settings.json");
        let stub = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/codex_stub.py");
        std::fs::write(
            &exe,
            format!(
                "#!{}\nimport json, os, runpy\nos.environ.update(json.load(open({:?}, encoding='utf-8')))\n\
                 runpy.run_path({:?}, run_name='__main__')\n",
                py.display(),
                settings.display().to_string(),
                stub.display().to_string()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let c = Codex { exe: exe.to_string_lossy().into(), log: home.join("codex.jsonl"), settings, home };
        c.mode("lines");
        Some(c)
    }
    fn mode(&self, m: &str) {
        let s = json!({"CODEX_STUB_LOG": self.log.to_string_lossy(), "CODEX_STUB_MODE": m});
        std::fs::write(&self.settings, s.to_string()).unwrap();
    }
    fn entries(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .map(|s| s.lines().map(|l| serde_json::from_str(l).unwrap()).collect())
            .unwrap_or_default()
    }
    fn argvs(&self) -> Vec<Vec<String>> {
        self.entries()
            .iter()
            .filter_map(|e| e.get("argv"))
            .map(|a| a.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect())
            .collect()
    }
    fn sent(&self) -> Vec<Value> {
        self.entries().iter().filter_map(|e| e.get("in").cloned()).collect()
    }
    fn config(&self) -> Config {
        Config {
            provider: "chatgpt:".into(),
            codex_bin: self.exe.clone(),
            data_dir: self.home.join("data").to_string_lossy().into(),
            ..Config::default()
        }
    }
    fn provider(&self) -> Arc<dyn Provider> {
        get_provider("chatgpt:", &self.config()).unwrap()
    }
}

macro_rules! codex_or_skip {
    () => {
        match Codex::new() {
            Some(c) => c,
            None => {
                eprintln!("skipped: no python3 for the Codex stub");
                return;
            }
        }
    };
}

fn run_stream(p: &dyn Provider) -> Result<String, Error> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let r = async {
            let mut s = p.stream(StreamRequest::new(msgs()).images(vec![frame()]));
            let mut out = String::new();
            while let Some(c) = s.next().await {
                out.push_str(&c?);
            }
            Ok(out)
        }
        .await;
        chatgpt::close_all().await;
        r
    })
}

// ------------------------------------------------------------------ finding and sign-in
fn make_exe(path: &Path, mode: u32) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    path.to_path_buf()
}

fn env_with(pairs: &[(&str, &str)], home: &Path) -> MapEnv {
    let mut e = MapEnv::new(pairs);
    e.home = home.to_path_buf();
    e.cwd = std::env::temp_dir();
    e
}

/// `find_codex` without the machine-wide folders, so a Codex installed on
/// this machine does not leak into the result.
fn find(codex_bin: &str, env: &MapEnv) -> Option<String> {
    chatgpt::find_codex_in(codex_bin, env, &[])
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn find_codex_uses_trusted_folders_and_never_installs() {
    let tmp = tmp_dir("find");
    let home = tmp.join("home");
    let exe = make_exe(&home.join(".local/bin/codex"), 0o755);
    // The GUI app's bare PATH has no codex; ~/.local/bin is searched too.
    assert_eq!(find("", &env_with(&[("PATH", "/usr/bin:/bin")], &home)), Some(s(&exe)));
    assert_eq!(find("", &env_with(&[("PATH", "/usr/bin")], &tmp.join("nobody"))), None);
    // An explicit absolute path wins and must be a trusted executable file.
    assert_eq!(find(&s(&exe), &env_with(&[], &home)), Some(s(&exe)));
    assert_eq!(find(&s(&tmp.join("missing")), &env_with(&[], &home)), None);
    assert_eq!(find("", &env_with(&[("RUSTFALL_CODEX_BIN", &s(&exe))], &tmp.join("x"))), Some(s(&exe)));
}

#[test]
fn relative_empty_and_current_folder_path_entries_never_run() {
    let tmp = tmp_dir("relpath");
    let work = tmp.join("work");
    let planted = make_exe(&work.join("codex"), 0o755);
    let nobody = tmp.join("nobody");
    let in_work = |pairs: &[(&str, &str)]| {
        let mut e = env_with(pairs, &nobody);
        e.cwd = work.clone();
        e
    };
    let w = s(&work);
    for path in [".", "", ":", "./", "work", w.as_str(), &format!("::{w}:"), "bin:."] {
        assert_eq!(find("", &in_work(&[("PATH", path)])), None, "{path}");
    }
    // A relative explicit choice is refused too, even though ./codex exists.
    assert_eq!(find("codex", &in_work(&[])), None);
    assert_eq!(find("./codex", &in_work(&[])), None);
    assert_eq!(find("", &in_work(&[("RUSTFALL_CODEX_BIN", "codex")])), None);
    // An absolute PATH folder that is not the current folder is fine.
    let other = make_exe(&tmp.join("tools/codex"), 0o755);
    let path = format!(".:{}", s(other.parent().unwrap()));
    assert_eq!(find("", &in_work(&[("PATH", &path)])), Some(s(&other)));
    assert!(planted.exists());
}

#[test]
fn usual_install_folders_win_over_earlier_path_folders() {
    let tmp = tmp_dir("usual");
    let home = tmp.join("home");
    let installed = make_exe(&home.join(".local/bin/codex"), 0o755);
    let shadow = make_exe(&tmp.join("early/codex"), 0o755);
    let env = env_with(&[("PATH", &s(shadow.parent().unwrap()))], &home);
    assert_eq!(find("", &env), Some(s(&installed)));
}

#[test]
fn codex_others_can_replace_is_refused() {
    for what in ["file", "folder", "link-target"] {
        let tmp = tmp_dir("replace");
        let nobody = tmp.join("nobody");
        let exe = match what {
            "file" => make_exe(&tmp.join("a/codex"), 0o757), // world-writable file
            "folder" => {
                let exe = make_exe(&tmp.join("b/codex"), 0o755);
                std::fs::set_permissions(exe.parent().unwrap(), std::fs::Permissions::from_mode(0o777)).unwrap();
                exe
            }
            _ => {
                let target = make_exe(&tmp.join("shared/codex.js"), 0o755);
                std::fs::set_permissions(target.parent().unwrap(), std::fs::Permissions::from_mode(0o777)).unwrap();
                let exe = tmp.join("c/codex");
                std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(&target, &exe).unwrap();
                exe
            }
        };
        assert_eq!(chatgpt::trusted_executable(&exe), None, "{what}");
        let env = env_with(&[("PATH", &s(exe.parent().unwrap()))], &nobody);
        assert_eq!(find("", &env), None, "{what}");
        assert_eq!(find(&s(&exe), &env_with(&[], &nobody)), None, "{what}");
        for d in std::fs::read_dir(&tmp).unwrap() {
            std::fs::set_permissions(d.unwrap().path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let good = make_exe(&tmp.join("d/codex"), 0o755);
        let link = tmp.join("e/codex");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert_eq!(chatgpt::trusted_executable(&link), Some(s(&link))); // the path found is kept, not its target
    }
}

#[test]
fn doctor_with_a_hostile_path_runs_nothing() {
    let tmp = tmp_dir("hostile");
    let work = tmp.join("work");
    let marker = tmp.join("ran");
    std::fs::create_dir_all(&work).unwrap();
    let exe = work.join("codex");
    std::fs::write(&exe, format!("#!/bin/sh\ntouch {}\necho Logged in using ChatGPT\n", marker.display())).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    for path in [".", ""] {
        let mut e = env_with(&[("PATH", path)], &tmp.join("nobody"));
        e.cwd = work.clone();
        let mut cfg = Config::with_env(e.arc());
        cfg.provider = "chatgpt:".into();
        let find = |c: &Config| chatgpt::find_codex_in(&c.codex_bin, c.env.as_ref(), &[]);
        let status = |codex: &str| chatgpt::login_status(codex, &chatgpt::run_cli);
        let (line, _) = chatgpt_plan_check_with(&cfg, &find, &status);
        assert!(line.contains("not found"), "{line}");
    }
    assert!(!marker.exists());
}

#[test]
fn login_status_is_a_category_never_the_output() {
    for (rc, out, expected) in [
        (0, "Logged in using ChatGPT", "chatgpt"),
        (0, "Logged in using an API key - sk-proj-***ABCDE", "api-key"),
        (1, "Not logged in", "signed-out"),
        (0, "something new", "unknown"),
    ] {
        let run = move |_: &[String]| Some(RunOut { code: rc, stdout: out.into(), stderr: String::new() });
        assert_eq!(chatgpt::login_status("/x/codex", &run), expected);
        assert_eq!(chatgpt::login_status("/x/codex", &|_: &[String]| None), "unknown");
    }
}

fn keep_env(env: &[String]) -> bool {
    env.iter().all(|k| {
        chatgpt::ENV_KEEP.contains(&k.as_str())
            || k == "PATH"
            || k.starts_with("LC_")
            || k.starts_with("CODEX_STUB_")
            // set by the macOS exec of a script or by Python itself
            || k == "__CF_USER_TEXT_ENCODING"
            || k == "PWD"
            || k == "SHLVL"
            || k == "_"
            // set by the /usr/bin/python3 shim (xcrun) the stub runs on
            || ["CPATH", "LIBRARY_PATH", "MANPATH", "SDKROOT"].contains(&k.as_str())
    })
}

#[test]
fn login_status_runs_only_the_cli() {
    let codex = codex_or_skip!();
    assert_eq!(chatgpt::login_status(&codex.exe, &chatgpt::run_cli), "chatgpt");
    assert_eq!(codex.argvs(), vec![vec!["login".to_string(), "status".into()]]);
    let env: Vec<String> = codex.entries()[0]["env"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().into()).collect();
    assert!(keep_env(&env), "{env:?}");
}

fn plan_cfg(provider: &str, codex_bin: &str) -> Config {
    Config { provider: provider.into(), codex_bin: codex_bin.into(), ..Config::default() }
}

#[test]
fn doctor_reports_presence_and_sign_in_without_tokens() {
    let codex = codex_or_skip!();
    let cfg = plan_cfg("chatgpt:", &codex.exe);
    let check = |cfg: &Config| rustfall_brain::cli::doctor::chatgpt_plan_check(cfg);
    let (line, fix) = check(&cfg);
    assert!(line.contains("signed in with ChatGPT") && line.contains(&codex.exe) && fix.is_none(), "{line}");
    codex.mode("api-key");
    let (line, _) = check(&cfg);
    assert!(line.contains("API key") && !line.contains("sk-") && !line.contains("1234"), "{line}");
    codex.mode("signed-out");
    let (line, fix) = check(&cfg);
    assert!(line.contains("not signed in") && fix.unwrap().contains("codex login"));
    let none = |_: &Config| None;
    let unused = |_: &str| "unknown";
    let (line, fix) = chatgpt_plan_check_with(&plan_cfg("openai:gpt-6-luna", ""), &none, &unused);
    assert!(line.contains("not found") && fix.is_none()); // optional when not selected
    let (_, fix) = chatgpt_plan_check_with(&plan_cfg("chatgpt:", ""), &none, &unused);
    let fix = fix.unwrap();
    assert!(!fix.contains("never") && fix.contains("Install it yourself"));
}

#[test]
fn chatgpt_needs_no_api_key_and_no_model() {
    assert_eq!(key_vendor("chatgpt:"), None);
    assert_eq!(key_vendor("codex:gpt-5"), None);
    let p = chatgpt::create("", &plan_cfg("chatgpt:", "/nonexistent/codex")).unwrap();
    assert_eq!(p.name(), "chatgpt:default");
    assert_eq!(p.codex_bin(), None);
    assert_eq!(p.coordinate_space(), "pixels");
    assert_eq!(get_provider("chatgpt:some-model", &Config::default()).unwrap().name(), "chatgpt:some-model");
}

#[test]
fn missing_cli_fails_with_plain_words() {
    let _s = serial();
    let p = get_provider("chatgpt:", &plan_cfg("chatgpt:", "/nonexistent/codex")).unwrap();
    let e = run_stream(p.as_ref()).unwrap_err();
    assert!(e.message.contains("could not find a trusted Codex CLI"), "{e}");
}

// ------------------------------------------------------------------------ lockdown
#[test]
fn launch_argv_turns_off_tools_and_mcp_servers() {
    let codex = codex_or_skip!();
    let argv = chatgpt::launch_argv(&codex.exe, &chatgpt::run_cli).unwrap();
    let disabled: HashSet<&str> = argv.windows(2).filter(|w| w[0] == "--disable").map(|w| w[1].as_str()).collect();
    assert_eq!(argv[..2], [codex.exe.clone(), "app-server".into()]);
    let want: HashSet<&str> =
        ["shell_tool", "unified_exec", "apps", "plugins", "web_search_request", "view_image", "multi_agent", "image_generation"]
            .into();
    assert_eq!(disabled, want); // only names this Codex knows
    assert!(argv.contains(&"web_search=\"disabled\"".to_string()));
    assert!(argv.contains(&"mcp_servers.demo-server.enabled=false".to_string()));
    assert!(argv.contains(&"mcp_servers.already-off.enabled=false".to_string()));
    let off: HashSet<String> = ["demo-server", "already-off"].map(String::from).into();
    assert_eq!(chatgpt::disabled_mcp_servers(&argv), off);
    let mcp_run = codex.argvs().into_iter().find(|a| a.contains(&"mcp".to_string())).unwrap();
    assert_eq!(mcp_run[mcp_run.len() - 3..], ["mcp".to_string(), "list".into(), "--json".into()]);
    assert!(mcp_run.contains(&"plugins".to_string()));
    assert!(!argv.iter().any(|a| a.contains("plugin-server")));
}

#[test]
fn plugin_servers_seen_without_the_disable_flags_would_break_the_launch() {
    let codex = codex_or_skip!();
    let _s = serial();
    let full = chatgpt::mcp_server_names(&codex.exe, &chatgpt::run_cli, &[]).unwrap();
    assert!(full.contains(&"plugin-server".to_string()));
    let argv = chatgpt::launch_argv(&codex.exe, &chatgpt::run_cli).unwrap();
    let mut bad = argv.clone();
    bad.extend(["-c".to_string(), "mcp_servers.plugin-server.enabled=false".into()]);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let go = |a: Vec<String>| {
        rt.block_on(async {
            let r = chatgpt::shared_client(&a, None, None).await.map(|_| ());
            chatgpt::close_all().await;
            r
        })
    };
    let e = go(bad).unwrap_err();
    assert!(e.message.contains("invalid transport"), "{e}");
    go(argv).unwrap(); // the real command line starts and passes the MCP check
}

#[test]
fn a_codex_that_cannot_turn_off_the_shell_is_refused() {
    let codex = codex_or_skip!();
    codex.mode("no-shell-feature");
    let e = chatgpt::launch_argv(&codex.exe, &chatgpt::run_cli).unwrap_err();
    assert!(e.message.contains("cannot turn off shell_tool"), "{e}");
}

#[test]
fn mcp_server_names_that_cannot_be_turned_off_are_refused() {
    let run = |argv: &[String]| {
        if argv[1..3] == ["features".to_string(), "list".into()] {
            return Some(RunOut { code: 0, stdout: "shell_tool stable true\n".into(), stderr: String::new() });
        }
        Some(RunOut { code: 0, stdout: json!([{"name": "my.server", "enabled": true}]).to_string(), stderr: String::new() })
    };
    let e = chatgpt::launch_argv("/x/codex", &run).unwrap_err();
    assert!(e.message.contains("my.server"), "{e}");
}

#[test]
fn mcp_list_that_cannot_be_read_stops_the_launch() {
    for mode in ["mcp-list-fails", "mcp-list-garbage"] {
        let codex = codex_or_skip!();
        let _s = serial();
        codex.mode(mode);
        let e = chatgpt::launch_argv(&codex.exe, &chatgpt::run_cli).unwrap_err();
        assert!(e.message.contains("could not list Codex MCP servers"), "{e}");
        let e = run_stream(codex.provider().as_ref()).unwrap_err();
        assert!(e.message.contains("could not list Codex MCP servers"), "{e}");
        assert!(!codex.argvs().iter().any(|a| a.first().map(String::as_str) == Some("app-server"))); // never started
    }
}

#[test]
fn mcp_names_are_all_or_nothing() {
    let cases: [(Option<&str>, i32); 8] = [
        (Some(""), 0),
        (Some("{}"), 0),
        (Some(r#"{"name": "x"}"#), 0),
        (Some(r#"[{"enabled": true}]"#), 0),
        (Some(r#"[{"name": 3}]"#), 0),
        (Some(r#"["x"]"#), 0),
        (None, 0),
        (Some("[]"), 2),
    ];
    for (stdout, rc) in cases {
        let run = move |_: &[String]| Some(RunOut { code: rc, stdout: stdout.unwrap_or("").into(), stderr: String::new() });
        assert_eq!(chatgpt::mcp_server_names("/x/codex", &run, &[]), None, "{stdout:?}");
        assert_eq!(chatgpt::mcp_server_names("/x/codex", &|_: &[String]| None, &[]), None);
    }
    let ok = |_: &[String]| Some(RunOut { code: 0, stdout: "[]".into(), stderr: String::new() });
    assert_eq!(chatgpt::mcp_server_names("/x/codex", &ok, &[]), Some(vec![]));
}

#[test]
fn app_server_must_prove_no_mcp_server_is_on() {
    for (mode, want) in [
        ("mcp-still-on", "'plugin-server' is still on"),
        ("mcp-status-unsupported", "could not confirm that Codex MCP servers are off"),
    ] {
        let codex = codex_or_skip!();
        let _s = serial();
        codex.mode(mode);
        let e = run_stream(codex.provider().as_ref()).unwrap_err();
        assert!(e.message.contains(want), "{e}");
        let sent: Vec<String> =
            codex.sent().iter().filter_map(|m| m.get("method").and_then(Value::as_str).map(String::from)).collect();
        assert!(sent.contains(&"mcpServerStatus/list".to_string()) && !sent.contains(&"thread/start".to_string()));
    }
}

#[test]
fn codex_gets_a_trimmed_environment_and_no_api_keys() {
    let tmp = tmp_dir("childenv");
    let env = env_with(
        &[
            ("OPENAI_API_KEY", "sk-test-not-for-codex-0000"),
            ("OPENROUTER_API_KEY", "sk-or-test-0000"),
            ("RUSTFALL_APP_KEYS", "OPENAI_API_KEY"),
            ("PATH", ".:/usr/bin"),
            ("HOME", "/h"),
            ("LC_ALL", "C"),
        ],
        &tmp,
    );
    let child = chatgpt::child_env("/usr/bin/true", &env);
    let keys: HashSet<&str> = child.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["HOME", "LC_ALL", "PATH"].into());
    let path = &child.iter().find(|(k, _)| k == "PATH").unwrap().1;
    assert!(path.split(':').all(|d| Path::new(d).is_absolute()), "{path}");

    // And on the wire: every Codex run the provider makes.
    let codex = codex_or_skip!();
    let _s = serial();
    run_stream(codex.provider().as_ref()).unwrap();
    let runs = codex.entries().into_iter().filter(|e| e.get("argv").is_some()).collect::<Vec<_>>();
    let home = std::fs::canonicalize(std::env::var("HOME").unwrap()).unwrap();
    let workdir = std::fs::canonicalize(codex.home.join("data/chatgpt-workdir")).unwrap();
    for e in &runs {
        let env: Vec<String> = e["env"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().into()).collect();
        assert!(!env.iter().any(|k| k.ends_with("_API_KEY") || k == "RUSTFALL_APP_KEYS"), "{env:?}");
        assert!(keep_env(&env), "{env:?}");
        assert!(e["path"].as_str().unwrap().split(':').all(|d| Path::new(d).is_absolute()));
        let cwd = PathBuf::from(e["cwd"].as_str().unwrap());
        assert!(cwd == home || cwd == workdir, "{cwd:?}");
    }
    assert_eq!(runs.len(), 3);
}

#[test]
fn tool_lines_are_cleaned_and_capped() {
    assert_eq!(
        chatgpt::split_lines(&json!({"lines": ["press cmd+t", " ", 3, "a\nb", "  wait 10  "]})),
        ["press cmd+t", "a", "b", "wait 10"]
    );
    assert_eq!(chatgpt::split_lines(&json!({"lines": "done \"x\""})), ["done \"x\""]);
    assert!(chatgpt::split_lines(&json!({"nope": 1})).is_empty() && chatgpt::split_lines(&Value::Null).is_empty());
    assert_eq!(chatgpt::split_lines(&json!({"lines": vec!["wait 1"; 100]})).len(), chatgpt::MAX_LINES_PER_CALL);
    assert_eq!(chatgpt::split_lines(&json!({"lines": ["x".repeat(5000)]}))[0].len(), chatgpt::MAX_LINE_CHARS);
}

#[test]
fn input_keeps_images_in_memory_and_prompt_in_instructions() {
    let (instructions, items) = chatgpt::build_input(&msgs(), &[frame()]);
    assert!(instructions.starts_with(chatgpt::TOOL_PREAMBLE) && instructions.ends_with("SYSTEM PROMPT"));
    assert_eq!(items[0], json!({"type": "image", "url": frame().data_url()})); // a data URL: no file on disk
    assert_eq!(items[1]["type"], "text");
    assert_eq!(items[1]["text"], "Task: open a new Safari tab");
}

// ----------------------------------------------------------- in-memory transport
type Msg = Map<String, Value>;

/// Codex on the other end of two channels, driven by a test task.
struct MemoryTransport {
    to_codex: mpsc::UnboundedSender<Msg>,
    from_codex_tx: mpsc::UnboundedSender<Option<Msg>>,
    from_codex: tokio::sync::Mutex<mpsc::UnboundedReceiver<Option<Msg>>>,
    sent: Arc<Mutex<Vec<Value>>>,
}

impl RpcTransport for MemoryTransport {
    fn send(&self, msg: Value) -> BoxFuture<'_, Result<(), Error>> {
        self.sent.lock().unwrap().push(msg.clone());
        let _ = self.to_codex.send(msg.as_object().unwrap().clone());
        Box::pin(async { Ok(()) })
    }
    fn recv(&self) -> BoxFuture<'_, Option<Msg>> {
        Box::pin(async move { self.from_codex.lock().await.recv().await.flatten() })
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        let _ = self.from_codex_tx.send(None);
        Box::pin(async {})
    }
}

type Out = mpsc::UnboundedSender<Option<Msg>>;

fn obj(v: Value) -> Option<Msg> {
    Some(v.as_object().unwrap().clone())
}

fn note(method: &str, params: Value) -> Value {
    let mut p = json!({"threadId": "T", "turnId": "U"});
    p.as_object_mut().unwrap().extend(params.as_object().unwrap().clone());
    json!({"method": method, "params": p})
}

fn with_id(id: u64, mut v: Value) -> Value {
    v["id"] = json!(id);
    v
}

async fn fake_codex(mut rx: mpsc::UnboundedReceiver<Msg>, out: Out, on_turn: Arc<dyn Fn(&Out) + Send + Sync>) {
    while let Some(msg) = rx.recv().await {
        let rid = msg.get("id").cloned().unwrap_or(Value::Null);
        let reply = |result: Value| {
            let _ = out.send(obj(json!({"id": rid, "result": result})));
        };
        match msg.get("method").and_then(Value::as_str) {
            Some("initialize") => reply(json!({})),
            Some("account/read") => reply(json!({"account": {"type": "chatgpt", "planType": "plus"}})),
            Some("mcpServerStatus/list") => reply(json!({"data": [], "nextCursor": null})),
            Some("thread/start") => reply(json!({"thread": {"id": "T"}})),
            Some("turn/start") => {
                reply(json!({"turn": {"id": "U", "status": "inProgress", "items": []}}));
                on_turn(&out);
            }
            Some("turn/interrupt") => reply(json!({})),
            _ => {}
        }
    }
}

/// Run `consume` against a provider wired to an in-memory Codex; returns its
/// result and every message rustfall sent.
fn run_memory<T, F>(on_turn: impl Fn(&Out) + Send + Sync + 'static, consume: F) -> (T, Vec<Value>)
where
    F: for<'a> FnOnce(&'a ChatGPTProvider) -> BoxFuture<'a, T>,
{
    let _s = serial();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let (to_tx, to_rx) = mpsc::unbounded_channel();
        let (from_tx, from_rx) = mpsc::unbounded_channel();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let t: Arc<dyn RpcTransport> = Arc::new(MemoryTransport {
            to_codex: to_tx,
            from_codex_tx: from_tx.clone(),
            from_codex: tokio::sync::Mutex::new(from_rx),
            sent: sent.clone(),
        });
        let peer = tokio::spawn(fake_codex(to_rx, from_tx, Arc::new(on_turn)));
        let factory: TransportFactory = Arc::new(move |_, _| Ok(t.clone()));
        let p = ChatGPTProvider::with_transport("", vec!["codex".into(), "app-server".into()], Some(factory));
        let r = consume(&p).await;
        peer.abort();
        chatgpt::close_all().await;
        let sent = sent.lock().unwrap().clone();
        (r, sent)
    })
}

async fn drain(p: &ChatGPTProvider) -> Result<Vec<String>, Error> {
    let mut s = p.stream(StreamRequest::new(msgs()));
    let mut out = vec![];
    while let Some(c) = s.next().await {
        out.push(c?);
    }
    Ok(out)
}

#[test]
fn tool_call_lines_stream_out_and_codex_gets_an_answer() {
    let turn = |out: &Out| {
        let _ = out.send(obj(note("item/started", json!({"item": {"type": "reasoning", "id": "r"}}))));
        let call = note(
            "item/tool/call",
            json!({"callId": "c", "tool": "rustfall_commands", "arguments": {"lines": ["press cmd+t", "done \"ok\""]}}),
        );
        let _ = out.send(obj(with_id(7, call)));
        let _ = out.send(obj(note("item/agentMessage/delta", json!({"itemId": "a", "delta": "All queued."}))));
        let _ = out.send(obj(note("turn/completed", json!({"turn": {"id": "U", "status": "completed"}}))));
    };
    let (chunks, sent) = run_memory(turn, |p| Box::pin(drain(p)));
    assert_eq!(chunks.unwrap(), ["press cmd+t\n", "done \"ok\"\n"]); // the chat text after the call is not a command
    let answer = sent.iter().find(|m| m.get("id") == Some(&json!(7))).unwrap();
    assert_eq!(answer["result"]["success"], true);
    assert_eq!(answer["result"]["contentItems"][0]["type"], "inputText");
    let start = &sent.iter().find(|m| m["method"] == "thread/start").unwrap()["params"];
    assert_eq!(
        (start["sandbox"].as_str(), start["approvalPolicy"].as_str(), &start["ephemeral"]),
        (Some("read-only"), Some("never"), &json!(true))
    );
    assert_eq!(
        start["dynamicTools"].as_array().unwrap().iter().map(|t| t["name"].clone()).collect::<Vec<_>>(),
        [json!("rustfall_commands")]
    );
    let init = &sent.iter().find(|m| m["method"] == "initialize").unwrap()["params"];
    assert_eq!(init["capabilities"], json!({"experimentalApi": true}));
    assert!(!sent.iter().any(|m| m["method"] == "turn/interrupt")); // completed turns are not interrupted
}

#[test]
fn any_other_tool_stops_the_step_and_interrupts_codex() {
    for item in [
        json!({"type": "commandExecution", "id": "c", "command": "ls"}),
        json!({"type": "webSearch", "id": "w", "query": "x"}),
        json!({"type": "mcpToolCall", "id": "m", "server": "s", "tool": "t"}),
        json!({"type": "dynamicToolCall", "id": "d", "tool": "something_else"}),
    ] {
        let turn = move |out: &Out| {
            let _ = out.send(obj(note("item/started", json!({"item": item}))));
        };
        let (r, sent) = run_memory(turn, |p| {
            Box::pin(async move {
                let r = drain(p).await;
                tokio::time::sleep(Duration::from_millis(50)).await; // let the fire-and-forget interrupt go out
                r
            })
        });
        assert!(r.unwrap_err().message.contains("does not allow"));
        let last = sent.last().unwrap();
        assert_eq!(*last, json!({"method": "turn/interrupt", "id": last["id"], "params": {"threadId": "T", "turnId": "U"}}));
    }
}

#[test]
fn approval_requests_are_cancelled() {
    let turn = |out: &Out| {
        let _ = out.send(obj(with_id(9, note("item/commandExecution/requestApproval", json!({"itemId": "c", "command": "rm"})))));
    };
    let (r, sent) = run_memory(turn, |p| Box::pin(drain(p)));
    assert!(r.unwrap_err().message.contains("does not allow"));
    assert!(sent.contains(&json!({"id": 9, "result": {"decision": "cancel"}})));
}

#[test]
fn stopping_mid_turn_interrupts_codex() {
    // Esc twice drops the brain's stream while Codex is still thinking.
    let turn = |out: &Out| {
        let call =
            note("item/tool/call", json!({"callId": "c", "tool": "rustfall_commands", "arguments": {"lines": ["press cmd+t"]}}));
        let _ = out.send(obj(with_id(7, call)));
    };
    let (first, sent) = run_memory(turn, |p| {
        Box::pin(async move {
            let mut s = p.stream(StreamRequest::new(msgs()));
            let first = s.next().await.unwrap().unwrap();
            let _ = tokio::time::timeout(Duration::from_millis(20), s.next()).await;
            drop(s);
            tokio::time::sleep(Duration::from_millis(50)).await;
            first
        })
    });
    assert_eq!(first, "press cmd+t\n");
    assert!(sent.iter().any(|m| m["method"] == "turn/interrupt"));
}

// ---------------------------------------------------------------- the stub process
#[test]
fn stub_process_round_trip_is_locked_down_on_the_wire() {
    let codex = codex_or_skip!();
    let _s = serial();
    let cfg = codex.config();
    let p = chatgpt::create("", &cfg).unwrap();
    assert_eq!(run_stream(&p).unwrap(), "press cmd+t\ndone \"opened a new Safari tab\"\n");
    let t = p.timing().unwrap();
    assert_eq!((t.input_tokens, t.output_tokens), (Some(1200), Some(30)));
    let argvs = codex.argvs();
    assert!(argvs.contains(&vec!["features".to_string(), "list".into()]));
    assert!(argvs.iter().any(|a| a.ends_with(&["mcp".to_string(), "list".into(), "--json".into()])));
    assert!(!argvs.iter().any(|a| a.starts_with(&["login".to_string(), "status".into()]))); // sign-in from account/read
    let sent = codex.sent();
    let methods: Vec<&str> = sent.iter().map(|m| m.get("method").and_then(Value::as_str).unwrap_or("")).collect();
    assert_eq!(
        methods[..6],
        ["initialize", "initialized", "account/read", "mcpServerStatus/list", "mcpServerStatus/list", "thread/start"]
    );
    let start = &sent[5]["params"];
    let cwd = PathBuf::from(start["cwd"].as_str().unwrap());
    assert_eq!(cwd, codex.home.join("data/chatgpt-workdir")); // an empty folder, not the user's project
    assert_eq!(common_safety::mode(&cwd), 0o700);
    assert_eq!(std::fs::read_dir(&cwd).unwrap().count(), 0);
}

#[test]
fn signed_out_codex_fails_with_the_sign_in_hint() {
    let codex = codex_or_skip!();
    let _s = serial();
    codex.mode("signed-out");
    let e = run_stream(codex.provider().as_ref()).unwrap_err();
    assert!(e.message.contains("not signed in") && e.message.contains("codex login"), "{e}");
}

#[test]
fn shell_attempt_from_stub_fails_closed() {
    let codex = codex_or_skip!();
    let _s = serial();
    codex.mode("shell");
    let e = run_stream(codex.provider().as_ref()).unwrap_err();
    assert!(e.message.contains("commandExecution"), "{e}");
}

#[test]
fn lines_written_as_text_still_go_to_the_parser() {
    let codex = codex_or_skip!();
    let _s = serial();
    codex.mode("text");
    assert_eq!(run_stream(codex.provider().as_ref()).unwrap(), "press cmd+t\ndone \"typed as text\"\n");
}

#[test]
fn a_hung_turn_times_out_and_is_interrupted() {
    let codex = codex_or_skip!();
    let _s = serial();
    codex.mode("hang");
    let p = chatgpt::create("", &codex.config()).unwrap().turn_timeout(Duration::from_millis(500));
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let e = rt.block_on(async {
        let mut s = p.stream(StreamRequest::new(msgs()));
        let mut err = None;
        while let Some(c) = s.next().await {
            if let Err(e) = c {
                err = Some(e);
            }
        }
        drop(s);
        tokio::time::sleep(Duration::from_millis(300)).await;
        chatgpt::close_all().await;
        err.unwrap()
    });
    assert!(e.message.contains("longer than"), "{e}");
    assert!(codex.sent().iter().any(|m| m["method"] == "turn/interrupt"));
}

#[test]
fn one_codex_process_serves_many_turns() {
    let codex = codex_or_skip!();
    let _s = serial();
    let p = codex.provider();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let outs = rt.block_on(async {
        let mut outs = vec![];
        for _ in 0..3 {
            let mut s = p.stream(StreamRequest::new(msgs()));
            let mut o = String::new();
            while let Some(c) = s.next().await {
                o.push_str(&c.unwrap());
            }
            outs.push(o);
        }
        chatgpt::close_all().await;
        outs
    });
    assert_eq!(outs.len(), 3);
    assert_eq!(codex.argvs().iter().filter(|a| a.first().map(String::as_str) == Some("app-server")).count(), 1);
}
