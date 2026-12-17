//! A headless Chromium of its own, driven over the Chrome DevTools Protocol.
//!
//! Every [`Chrome`] starts a fresh browser: a new temporary profile (no
//! cookies, no logged-in accounts), `--remote-debugging-port=0` (the port is
//! read back from `DevToolsActivePort`), a fixed 1280x800 viewport at scale 1.
//! Nothing it does reaches the user's desktop, pointer, keyboard or keychain.
//! The process is killed and the profile removed on drop.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

/// Env var naming the Chromium binary to use instead of the Playwright one.
pub const CHROME_ENV: &str = "RUSTFALL_CHROME";
pub const VIEWPORT: [u32; 2] = [1280, 800];
/// How long one CDP call may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// Where the Chromium binary is: `RUSTFALL_CHROME`, else the newest
/// Playwright download in its cache.
pub fn find_binary() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os(CHROME_ENV).filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        return if p.is_file() { Ok(p) } else { Err(format!("{CHROME_ENV}={} is not a file", p.display())) };
    }
    let cache = playwright_cache().ok_or("no home folder to look for Playwright's Chromium in")?;
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&cache)
        .map_err(|_| {
            format!("no Chromium found: set {CHROME_ENV} or run `npx playwright install chromium` ({})", cache.display())
        })?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("chromium-")))
        .collect();
    // chromium-1255 before chromium-1228: newest first.
    dirs.sort_by_key(|p| std::cmp::Reverse(p.file_name().and_then(|n| n.to_str()).and_then(|n| n[9..].parse::<u32>().ok())));
    dirs.iter()
        .flat_map(|d| binary_candidates(d))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("no Chromium binary under {}: set {CHROME_ENV}", cache.display()))
}

fn playwright_cache() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)?;
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Caches/ms-playwright")
    } else if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or(home.join("AppData/Local")).join("ms-playwright")
    } else {
        home.join(".cache/ms-playwright")
    })
}

/// The binary inside one Playwright `chromium-NNNN` folder, per OS.
fn binary_candidates(dir: &Path) -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        ["chrome-mac-arm64", "chrome-mac", "chrome-mac-x64"]
            .iter()
            .flat_map(|d| {
                [
                    dir.join(d).join("Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"),
                    dir.join(d).join("Chromium.app/Contents/MacOS/Chromium"),
                ]
            })
            .collect()
    } else if cfg!(windows) {
        vec![dir.join("chrome-win64/chrome.exe"), dir.join("chrome-win/chrome.exe")]
    } else {
        vec![dir.join("chrome-linux64/chrome"), dir.join("chrome-linux/chrome")]
    }
}

fn temp_profile() -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("rustfall-browser-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create a profile folder: {e}"))?;
    Ok(dir)
}

/// One headless browser with one page, and the DevTools connection to it.
pub struct Chrome {
    child: Child,
    profile: PathBuf,
    pub cdp: Cdp,
}

impl Chrome {
    pub fn launch() -> Result<Chrome, String> {
        let bin = find_binary()?;
        let profile = temp_profile()?;
        let [w, h] = VIEWPORT;
        let child = Command::new(&bin)
            .args([
                "--headless=new",
                "--remote-debugging-port=0",
                &format!("--user-data-dir={}", profile.display()),
                &format!("--window-size={w},{h}"),
                "--force-device-scale-factor=1",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-default-apps",
                "--disable-extensions",
                "--disable-sync",
                "--disable-features=Translate,MediaRouter,OptimizationHints",
                "--mute-audio",
                "--disable-breakpad",
                "--disable-crash-reporter",
                // Never touch the user's keychain or password store.
                "--password-store=basic",
                "--use-mock-keychain",
                "about:blank",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
        let mut guard = Chrome { child, profile, cdp: Cdp::closed() };
        let port = guard.wait_port(Duration::from_secs(20))?;
        let ws_url = page_ws_url(port, Duration::from_secs(10))?;
        guard.cdp = Cdp::connect(&ws_url)?;
        guard.setup()?;
        Ok(guard)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    fn wait_port(&mut self, timeout: Duration) -> Result<u16, String> {
        let file = self.profile.join("DevToolsActivePort");
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(format!("Chromium exited at start ({status})"));
            }
            if let Ok(text) = std::fs::read_to_string(&file)
                && let Some(port) = text.lines().next().and_then(|l| l.trim().parse::<u16>().ok())
            {
                return Ok(port);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err("Chromium did not open its DevTools port".into())
    }

    /// Fixed viewport, a normal user agent, same-tab popups, dialogs answered.
    fn setup(&mut self) -> Result<(), String> {
        let [w, h] = VIEWPORT;
        let c = &mut self.cdp;
        c.call("Page.enable", json!({}))?;
        c.call("Runtime.enable", json!({}))?;
        c.call("Emulation.setDeviceMetricsOverride", json!({"width": w, "height": h, "deviceScaleFactor": 1, "mobile": false}))?;
        let version = c.call("Browser.getVersion", json!({}))?;
        let ua = version["userAgent"].as_str().unwrap_or_default().replace("HeadlessChrome", "Chrome");
        if !ua.is_empty() {
            c.call("Emulation.setUserAgentOverride", json!({"userAgent": ua, "acceptLanguage": "en-GB,en"}))?;
        }
        c.call("Page.addScriptToEvaluateOnNewDocument", json!({"source": PAGE_PRELUDE}))?;
        Ok(())
    }

    /// Navigate and wait (at most `timeout`) for the page to finish loading.
    pub fn navigate(&mut self, url: &str, timeout: Duration) -> Result<(), String> {
        let r = self.cdp.call("Page.navigate", json!({ "url": url }))?;
        if let Some(e) = r["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(format!("navigate {url}: {e}"));
        }
        self.cdp.wait_loaded(timeout);
        Ok(())
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = self.cdp.call_timeout("Browser.close", json!({}), Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

/// Runs in every document before its own scripts: popups and `_blank`
/// links stay in this one tab (the harness has no tab strip).
const PAGE_PRELUDE: &str = r#"(() => {
  window.open = function (u) { if (u) { location.href = new URL(u, location.href).href; } return window; };
  document.addEventListener('click', (e) => {
    const a = e.target && e.target.closest ? e.target.closest('a[target]') : null;
    if (a) a.removeAttribute('target');
  }, true);
})();"#;

/// The DevTools websocket of the first page target.
fn page_ws_url(port: u16, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let body = http_get("127.0.0.1", port, "/json/list").unwrap_or_default();
        if let Ok(Value::Array(targets)) = serde_json::from_str::<Value>(&body)
            && let Some(url) =
                targets.iter().find(|t| t["type"] == "page").and_then(|t| t["webSocketDebuggerUrl"].as_str()).map(str::to_string)
        {
            return Ok(url);
        }
        if Instant::now() >= deadline {
            return Err("Chromium lists no page to drive".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A plain HTTP/1.1 GET on loopback; the body as text. Reads by
/// Content-Length: DevTools keeps the connection open whatever we ask.
pub fn http_get(host: &str, port: u16, path: &str) -> Result<String, String> {
    let mut s = TcpStream::connect((host, port)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
    let mut r = BufReader::new(s);
    let mut length = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            return Err("HTTP response ended in its headers".into());
        }
        let l = line.trim_end().to_ascii_lowercase();
        if l.is_empty() {
            break;
        }
        if let Some(n) = l.strip_prefix("content-length:") {
            length = n.trim().parse::<usize>().ok();
        }
        chunked |= l.starts_with("transfer-encoding:") && l.contains("chunked");
    }
    let mut body = Vec::new();
    match length {
        Some(n) if !chunked => {
            body.resize(n, 0);
            r.read_exact(&mut body).map_err(|e| e.to_string())?;
        }
        _ => {
            // No length: read until the server closes (or the timeout).
            let _ = r.read_to_end(&mut body);
        }
    }
    let text = String::from_utf8_lossy(&body).to_string();
    Ok(if chunked { dechunk(&text) } else { text })
}

fn dechunk(mut body: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = body.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        body = rest[n..].trim_start_matches("\r\n");
    }
    out
}

/// A synchronous DevTools connection to one page.
pub struct Cdp {
    ws: Option<WebSocket<TcpStream>>,
    next_id: u64,
    /// Events read while waiting for a reply, oldest first (kept short).
    pub events: VecDeque<Value>,
}

impl Cdp {
    fn closed() -> Cdp {
        Cdp { ws: None, next_id: 0, events: VecDeque::new() }
    }

    pub fn connect(url: &str) -> Result<Cdp, String> {
        let rest = url.strip_prefix("ws://").ok_or("DevTools URL is not ws://")?;
        let authority = rest.split('/').next().unwrap_or_default();
        let stream = TcpStream::connect(authority).map_err(|e| format!("cannot reach DevTools: {e}"))?;
        stream.set_nodelay(true).ok();
        let (ws, _) = tungstenite::client::client(url, stream).map_err(|e| format!("DevTools handshake failed: {e}"))?;
        Ok(Cdp { ws: Some(ws), next_id: 0, events: VecDeque::new() })
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.call_timeout(method, params, CALL_TIMEOUT)
    }

    pub fn call_timeout(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let msg = json!({ "id": id, "method": method, "params": params }).to_string();
        let ws = self.ws.as_mut().ok_or("DevTools is not connected")?;
        ws.send(Message::text(msg)).map_err(|e| format!("{method}: {e}"))?;
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("{method}: no answer from Chromium in {}s", timeout.as_secs()));
            }
            let Some(v) = self.read(deadline - now)? else { continue };
            if v["id"].as_u64() == Some(id) {
                if let Some(e) = v.get("error") {
                    return Err(format!("{method}: {}", e["message"].as_str().unwrap_or("error")));
                }
                return Ok(v["result"].clone());
            }
            if v.get("method").is_some() {
                self.on_event(v)?;
            }
        }
    }

    /// One message, or None on timeout.
    fn read(&mut self, timeout: Duration) -> Result<Option<Value>, String> {
        let ws = self.ws.as_mut().ok_or("DevTools is not connected")?;
        ws.get_mut().set_read_timeout(Some(timeout.max(Duration::from_millis(1)))).map_err(|e| e.to_string())?;
        match ws.read() {
            Ok(Message::Text(t)) => Ok(serde_json::from_str(t.as_str()).ok()),
            Ok(Message::Close(_)) => Err("Chromium closed DevTools".into()),
            Ok(_) => Ok(None),
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
            Err(e) => Err(format!("DevTools: {e}")),
        }
    }

    /// A page dialog would block the page for good: answer it at once
    /// (accept alerts and confirms, leave prompts empty).
    fn on_event(&mut self, v: Value) -> Result<(), String> {
        if v["method"] == "Page.javascriptDialogOpening" {
            self.next_id += 1;
            let msg = json!({"id": self.next_id, "method": "Page.handleJavaScriptDialog", "params": {"accept": true}});
            if let Some(ws) = self.ws.as_mut() {
                ws.send(Message::text(msg.to_string())).map_err(|e| e.to_string())?;
            }
        }
        self.events.push_back(v);
        while self.events.len() > 64 {
            self.events.pop_front();
        }
        Ok(())
    }

    /// Drain events that arrived while nothing was being called.
    pub fn poll_events(&mut self) -> Result<(), String> {
        while let Some(v) = self.read(Duration::from_millis(1))? {
            if v.get("method").is_some() {
                self.on_event(v)?;
            }
        }
        Ok(())
    }

    /// Evaluate `expr` in the page and return its value (awaiting a promise).
    pub fn eval(&mut self, expr: &str) -> Result<Value, String> {
        let r = self.call("Runtime.evaluate", json!({"expression": expr, "returnByValue": true, "awaitPromise": true}))?;
        if let Some(ex) = r.get("exceptionDetails") {
            let msg = ex["exception"]["description"].as_str().or(ex["text"].as_str()).unwrap_or("exception");
            return Err(format!("page script failed: {}", msg.lines().next().unwrap_or(msg)));
        }
        Ok(r["result"]["value"].clone())
    }

    /// Poll `document.readyState` until complete, at most `timeout`.
    pub fn wait_loaded(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        std::thread::sleep(Duration::from_millis(100));
        while Instant::now() < deadline {
            if self.eval("document.readyState").ok().as_ref().and_then(Value::as_str) == Some("complete") {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// A JPEG of the viewport at `quality`, as one interleaved scan (see [`reencode`]).
    pub fn screenshot_jpeg(&mut self, quality: u8) -> Result<Vec<u8>, String> {
        let r = self.call("Page.captureScreenshot", json!({"format": "jpeg", "quality": 95, "fromSurface": true}))?;
        reencode(&crate::b64::decode(r["data"].as_str().ok_or("no screenshot data")?)?, quality)
    }
}

/// Chromium writes a baseline JPEG with one scan per colour component. Some
/// model providers decode that wrongly: the ChatGPT-plan model then reads y
/// coordinates about twice too large on a 1280x800 frame, though the same
/// pixels as one interleaved scan (as macOS ImageIO and the brain write
/// them) give exact positions. So frames are decoded and written again.
pub fn reencode(jpeg: &[u8], quality: u8) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .map_err(|e| format!("cannot decode the screenshot: {e}"))?
        .to_rgb8();
    let mut out = std::io::Cursor::new(Vec::new());
    let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100));
    img.write_with_encoder(enc).map_err(|e| format!("cannot encode the screenshot: {e}"))?;
    Ok(out.into_inner())
}

/// The number of components in each scan (SOS) of a JPEG, in order.
pub fn jpeg_scans(jpeg: &[u8]) -> Vec<u8> {
    let mut scans = Vec::new();
    let mut i = 2;
    while i + 4 < jpeg.len() && jpeg[i] == 0xFF {
        let marker = jpeg[i + 1];
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if marker == 0xDA {
            scans.push(jpeg[i + 4]);
            // Skip the entropy-coded data to the next marker that is not a stuffed 0xFF00 or a restart.
            i += 2 + len;
            while i + 1 < jpeg.len() && !(jpeg[i] == 0xFF && jpeg[i + 1] != 0 && !(0xD0..=0xD7).contains(&jpeg[i + 1])) {
                i += 1;
            }
            continue;
        }
        if marker == 0xD9 {
            break;
        }
        i += 2 + len;
    }
    scans
}

/// `[width, height]` of a baseline or progressive JPEG, from its SOF marker.
pub fn jpeg_size(jpeg: &[u8]) -> Option<[u32; 2]> {
    let mut i = 2;
    while i + 9 < jpeg.len() {
        if jpeg[i] != 0xFF {
            return None;
        }
        let marker = jpeg[i + 1];
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let h = u16::from_be_bytes([jpeg[i + 5], jpeg[i + 6]]) as u32;
            let w = u16::from_be_bytes([jpeg[i + 7], jpeg[i + 8]]) as u32;
            return Some([w, h]);
        }
        i += 2 + len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_size_of_a_jpeg() {
        let fixture = include_bytes!("../../core/fixtures/frame.jpg");
        assert_eq!(jpeg_size(fixture), Some([1280, 800]));
        assert_eq!(jpeg_size(b"not a jpeg"), None);
    }

    #[test]
    fn frames_are_one_interleaved_scan() {
        let fixture = include_bytes!("../../core/fixtures/frame.jpg");
        let out = reencode(fixture, 80).unwrap();
        assert_eq!((jpeg_size(&out), jpeg_scans(&out)), (Some([1280, 800]), vec![3]));
        assert!(reencode(b"not a jpeg", 80).is_err());
    }

    #[test]
    fn dechunks_a_chunked_body() {
        assert_eq!(dechunk("5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"), "hello world");
    }
}
