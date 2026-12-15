//! MCP tools, the HTTP endpoint's auth, the control channel and the local
//! fallback session. Ported from the MCP parts of tests/test_server.py and
//! from tests/test_data_dir.py.

mod server_support;

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use serde_json::{Value, json};

use rustfall_brain::capture::ring::FrameRing;
use rustfall_brain::clock::SessionClock;
use rustfall_brain::config::Config;
use rustfall_brain::host::{CaptureSettings, Grabbed, Grabber, ScreenCapture};
use rustfall_brain::mcp::{Bridge, Server, http};
use rustfall_brain::server::session::LocalCapture;
use rustfall_brain::server::{Factories, Session};
use rustfall_brain::types::DisplayGeometry;
use server_support::*;

async fn rpc(server: &Server, id: i64, method: &str, params: Value) -> Value {
    let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    server.handle(&msg).await.unwrap()
}

async fn tool(server: &Server, name: &str, arguments: Value) -> Value {
    rpc(server, 9, "tools/call", json!({"name": name, "arguments": arguments})).await["result"].clone()
}

fn text(result: &Value, i: usize) -> String {
    result["content"][i]["text"].as_str().unwrap_or("").to_string()
}

#[test]
fn sdk_tools() {
    run(async {
        let (mut ws, s) = client(config("fake", "fake", "fake:search"), Factories::default(), create("dry-run", json!({}))).await;
        let server = Server::new(Arc::new(s.clone()));
        let init = rpc(&server, 1, "initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}})).await;
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert!(server.handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await.is_none());
        let tools = rpc(&server, 2, "tools/list", json!({})).await["result"]["tools"].clone();
        let tools = tools.as_array().unwrap();
        assert!(tools.len() == 9 && tools.iter().all(|t| t["description"].is_string() && t["inputSchema"].is_object()));
        let observe = tool(&server, "rustfall_observe", json!({})).await;
        assert_eq!(observe["content"][1]["mimeType"], "image/jpeg");
        assert!(text(&observe, 0).contains("\"mode\": \"dry-run\""));
        assert_eq!(tool(&server, "rustfall_set_mode", json!({"mode": "drive"})).await["isError"], true);
        assert_eq!(tool(&server, "rustfall_set_mode", json!({"mode": "turbo"})).await["isError"], true);
        let q = json!({"name": "ok", "kind": "predicate", "instructions": "Ready?"});
        assert!(text(&tool(&server, "rustfall_decide", json!({"questions": [q]})).await, 0).contains("probability"));
        assert!(text(&tool(&server, "rustfall_act", json!({"lines": ["type \"sudo test\""]})).await, 0).contains("denied"));
        assert_eq!(tool(&server, "rustfall_act", json!({"lines": ["click 500 500"]})).await["isError"], true);
        let started = tool(&server, "rustfall_run_task", json!({"text": "hello"})).await;
        let key = serde_json::from_str::<Value>(&text(&started, 0)).unwrap()["task_id"].clone();
        ws.command().await;
        assert_eq!(tool(&server, "rustfall_stop", json!({})).await["isError"], false);
        assert!(text(&tool(&server, "rustfall_task_status", json!({"id": key})).await, 0).contains("stopped"));
        let tasks = tool(&server, "rustfall_tasks", json!({})).await;
        assert!(text(&tasks, 0).contains("hello") && tasks["structuredContent"]["result"].is_array());
        let unknown = rpc(&server, 3, "tools/call", json!({"name": "nope", "arguments": {}})).await;
        assert_eq!(unknown["error"]["code"], -32602);
        assert_eq!(rpc(&server, 4, "nope", json!({})).await["error"]["code"], -32601);
    });
}

#[test]
fn http_auth() {
    run(async {
        assert!(http::check_token(None).unwrap_err().message.contains("RUSTFALL_MCP_TOKEN"));
        assert!(http::check_token(Some("short")).is_err());
        assert!(http::check_token(Some(&format!("{} x", "a".repeat(40)))).is_err());
        let token = "0123456789abcdef".repeat(4);
        assert!(http::check_token(Some(&token)).is_ok());
        let s = Session::new(config("fake", "fake", "fake:search"), None);
        let server = Arc::new(Server::new(Arc::new(s)));
        let expected = Arc::new(format!("Bearer {token}").into_bytes());
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string();
        let post = |auth: Vec<String>| {
            let mut b = hyper::Request::builder().method("POST").uri("/mcp");
            for a in auth {
                b = b.header("authorization", a);
            }
            b.header("accept", "application/json, text/event-stream").body(Full::new(Bytes::from(body.clone()))).unwrap()
        };
        let good = format!("Bearer {token}");
        for auth in [vec![], vec!["Bearer wrong".to_string()], vec![good.clone(), good.clone()]] {
            let r = http::handle(server.clone(), expected.clone(), post(auth)).await;
            assert_eq!(r.status(), 401);
        }
        let r = http::handle(server.clone(), expected.clone(), post(vec![good.clone()])).await;
        assert_eq!(r.status(), 200);
        let text = String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(text.contains("rustfall_observe"));
        let get = hyper::Request::builder().uri("/mcp").header("authorization", good).body(Full::new(Bytes::new())).unwrap();
        assert_eq!(http::handle(server, expected, get).await.status(), 405);
    });
}

/// A white 128x96 screen, scaled and encoded with the capture settings.
struct White(CaptureSettings);

impl Grabber for White {
    fn grab(&mut self) -> std::result::Result<Grabbed, String> {
        let img = rustfall_brain::capture::downscale(
            &image::RgbImage::from_pixel(128, 96, image::Rgb([255, 255, 255])),
            self.0.max_edge,
        );
        let jpeg = rustfall_brain::capture::encode_jpeg(&img, self.0.jpeg_quality).map_err(|e| e.message)?;
        Ok(Grabbed { jpeg, width: img.width(), height: img.height(), changed: Some(true) })
    }
}

/// The session's capture, over a fake screen (no screen is read).
struct Fake(ScreenCapture);

impl LocalCapture for Fake {
    fn start(&mut self) {
        self.0.start();
    }
    fn stop(&mut self) {
        self.0.stop();
    }
}

fn one_shot(seen: Arc<Mutex<Vec<(f64, u32, u8)>>>) -> Factories {
    Factories {
        capture: Arc::new(move |cfg: &Config, ring: Arc<FrameRing>, clock: SessionClock| {
            let settings = CaptureSettings::from_config(cfg);
            seen.lock().unwrap().push((settings.fps, settings.max_edge, settings.jpeg_quality));
            let display = DisplayGeometry::new(1, 0.0, 0.0, 128.0, 96.0, 1.0);
            let c =
                ScreenCapture::with_grabber("white", Box::new(move || Box::new(White(settings))), display, settings, clock, ring);
            Ok(Box::new(Fake(c)) as Box<dyn LocalCapture>)
        }),
        ..Factories::default()
    }
}

#[test]
fn local_observe_uses_capture_settings() {
    run(async {
        let mut cfg = config("fake", "fake", "fake:search");
        (cfg.fps, cfg.max_edge, cfg.jpeg_quality, cfg.change_threshold, cfg.heartbeat_s) = (1.0, 64, 50, 4.0, 5.0);
        let seen = Arc::new(Mutex::new(vec![]));
        let session = Session::with_factories(cfg, None, one_shot(seen.clone()));
        let server = Server::new(Arc::new(session.clone()));
        let result = tool(&server, "rustfall_observe", json!({})).await;
        assert_eq!(result["isError"], false, "{result}");
        use base64::Engine as _;
        let jpeg = base64::engine::general_purpose::STANDARD.decode(result["content"][1]["data"].as_str().unwrap()).unwrap();
        let img = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((img.width(), img.height()), (64, 48));
        assert_eq!(*seen.lock().unwrap(), [(1.0, 64, 50)]);
        session.close().await;
    });
}

#[test]
fn fallback_starts_capture_and_simulates() {
    run(async {
        let home = temp_dir("bridge");
        let factory =
            Box::new(|| Ok(Session::with_factories(config("fake", "fake", "fake:search"), None, one_shot(Arc::default()))));
        let bridge = Bridge::with_local(home.clone(), 8765, factory);
        assert_eq!(bridge.call("observe", args(json!({}))).await.unwrap()["mode"], "dry-run");
        let out = bridge.call("act", args(json!({"lines": ["click 2 3"]}))).await.unwrap();
        assert!(out[0].as_str().unwrap().contains("simulated"), "{out}");
        for mode in ["background", "drive"] {
            assert!(bridge.call("set_mode", args(json!({"mode": mode}))).await.is_err());
        }
        rustfall_brain::mcp::Backend::close(&bridge).await;
        let _ = std::fs::remove_dir_all(home);
    });
}

/// A running brain: MCP calls reach the app's session over the control
/// socket; with no app connected they fall back to the local session.
#[cfg(unix)]
#[test]
fn bridge_reaches_the_app_session_through_the_control_socket() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    run(async {
        // A short path: unix socket paths are limited to about 104 bytes.
        let home = std::path::PathBuf::from(format!("/tmp/ffb-{}", rustfall_brain::telemetry::random_hex(8)));
        std::fs::create_dir_all(&home).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let brain_home = home.clone();
        let brain = tokio::spawn(async move {
            rustfall_brain::server::serve(listener, port, config("fake", "fake", "fake:search"), &brain_home, None).await
        });
        let sock = home.join(format!(".rustfall/control-{port}.sock"));
        let token_file = home.join(format!(".rustfall/brain-{port}.token"));
        while !sock.exists() || !token_file.exists() {
            tokio::task::yield_now().await;
        }
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the token file is owner-only");
        }
        let token = std::fs::read_to_string(&token_file).unwrap();
        assert_eq!(token.len(), 64);
        let local_built = Arc::new(Mutex::new(0));
        let built = local_built.clone();
        let factory = Box::new(move || {
            *built.lock().unwrap() += 1;
            Ok(Session::new(config("fake", "fake", "fake:search"), None))
        });
        let bridge = Bridge::with_local(home.clone(), port, factory);
        // No app yet: the brain says offline, the bridge uses a local session.
        assert_eq!(bridge.call("tasks", args(json!({}))).await.unwrap(), json!([]));
        assert_eq!(*local_built.lock().unwrap(), 1);
        // An app connects (offering background mode).
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut req = format!("ws://127.0.0.1:{port}/v1/session").into_client_request().unwrap();
        let nonce = rustfall_client_core::handshake::new_nonce().unwrap();
        req.headers_mut()
            .insert("authorization", rustfall_client_core::handshake::authorization(&token, &nonce).parse().unwrap());
        req.headers_mut().insert(rustfall_client_core::handshake::NONCE_HEADER, nonce.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::client_async(req, stream).await.unwrap();
        let create = json!({"type": "session.create", "data": {"mode": "dry-run", "modes": ["dry-run", "background"]}});
        ws.send(Message::text(create.to_string())).await.unwrap();
        let mut answer = Value::Null;
        for _ in 0..200 {
            match bridge.call("set_mode", args(json!({"mode": "background"}))).await {
                Ok(v) => {
                    answer = v;
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
            }
        }
        assert_eq!(answer, json!({"mode": "background"}));
        assert!(bridge.local().is_none(), "the local session closes once the app answers");
        let err = bridge.call("set_mode", args(json!({"mode": "drive"}))).await.unwrap_err();
        assert_eq!(err.message, "mode unavailable on this client");
        brain.abort();
        let _ = brain.await;
        assert!(!token_file.exists(), "the token file goes when the brain stops");
        let _ = std::fs::remove_dir_all(home);
    });
}

#[test]
fn control_requests_need_the_token_on_the_windows_port() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    run(async {
        let hub = rustfall_brain::server::Hub::new(config("fake", "fake", "fake:search"));
        for (line, token, want) in [
            ("{\"op\":\"tasks\"}\n", None, json!({"offline": true})),
            ("{\"op\":\"tasks\"}\n", Some("secret"), json!({"error": "unauthorized"})),
            ("{\"op\":\"tasks\",\"token\":\"nope\"}\n", Some("secret"), json!({"error": "unauthorized"})),
            ("{\"op\":\"tasks\",\"token\":\"secret\"}\n", Some("secret"), json!({"offline": true})),
        ] {
            let (mut a, b) = tokio::io::duplex(1 << 16);
            let task = tokio::spawn(hub.clone().control(b, token.map(str::to_string)));
            a.write_all(line.as_bytes()).await.unwrap();
            let mut out = String::new();
            a.read_to_string(&mut out).await.unwrap();
            task.await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(out.trim()).unwrap(), want, "{line}");
        }
    });
}

#[cfg(unix)]
mod data_dir {
    //! ~/.rustfall holds the brain's control socket, so it must stay private (0700).
    use std::os::unix::fs::PermissionsExt;

    use rustfall_brain::server::socket_path;

    use super::server_support::temp_dir;

    fn mode(p: &std::path::Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_fresh_home_gets_a_private_dir() {
        let home = temp_dir("home");
        assert_eq!(socket_path(&home, 8765).unwrap(), home.join(".rustfall/control-8765.sock"));
        assert_eq!(mode(&home.join(".rustfall")), 0o700);
    }

    #[test]
    fn task_store_then_brain_works_on_a_fresh_home() {
        let home = temp_dir("home");
        rustfall_brain::tasks::TaskStore::open(home.join(".rustfall/tasks.sqlite"), "").unwrap();
        assert_eq!(mode(&home.join(".rustfall")), 0o700);
        assert_eq!(socket_path(&home, 8765).unwrap(), home.join(".rustfall/control-8765.sock"));
    }

    #[test]
    fn brain_tightens_a_dir_others_could_only_read() {
        let home = temp_dir("home");
        std::fs::create_dir(home.join(".rustfall")).unwrap();
        std::fs::set_permissions(home.join(".rustfall"), std::fs::Permissions::from_mode(0o755)).unwrap();
        socket_path(&home, 8765).unwrap();
        assert_eq!(mode(&home.join(".rustfall")), 0o700);
    }

    #[test]
    fn brain_still_refuses_a_dir_others_could_write() {
        for unsafe_mode in [0o775, 0o777, 0o757] {
            let home = temp_dir("home");
            std::fs::create_dir(home.join(".rustfall")).unwrap();
            std::fs::set_permissions(home.join(".rustfall"), std::fs::Permissions::from_mode(unsafe_mode)).unwrap();
            let err = socket_path(&home, 8765).unwrap_err();
            assert_eq!(err.kind, "PermissionError");
            assert_eq!(mode(&home.join(".rustfall")), unsafe_mode);
        }
    }
}

#[test]
fn mcp_over_stdio_lists_and_calls_tools() {
    use std::io::{BufRead, BufReader, Write};
    let home = temp_dir("stdio");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rustfall"))
        .arg("mcp")
        .env("HOME", &home)
        .env("RUSTFALL_PORT", "1")
        .env_remove("OPENAI_API_KEY")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut ask = |msg: Value| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let init = ask(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}));
    assert_eq!(init["result"]["serverInfo"]["name"], "rustfall");
    let tools = ask(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 9);
    let tasks =
        ask(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "rustfall_tasks", "arguments": {}}}));
    assert_eq!(tasks["result"]["structuredContent"], json!({"result": []}), "{tasks}");
    drop(stdin);
    assert!(child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(home);
}
