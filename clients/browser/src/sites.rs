//! A tiny static file server on 127.0.0.1 for the mock sites in
//! `clients/browser/sites/`. One thread, one request per connection, GET and
//! HEAD only, never outside the site folder.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

/// The sites folder in this crate's source tree.
pub fn default_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sites")
}

pub struct Server {
    pub port: u16,
    _thread: JoinHandle<()>,
}

impl Server {
    /// Serve `root` on a free loopback port until the process exits.
    pub fn start(root: PathBuf) -> Result<Server, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("cannot start the site server: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let root = root.clone();
                std::thread::spawn(move || {
                    let _ = serve(stream, &root);
                });
            }
        });
        Ok(Server { port, _thread: thread })
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or_default() {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

/// The file a request path names under `root`, or None for anything that
/// would leave it. A folder serves its index.html.
pub fn resolve(root: &Path, url_path: &str) -> Option<PathBuf> {
    let path = url_path.split(['?', '#']).next().unwrap_or("/");
    let rel = Path::new(path.trim_start_matches('/'));
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let mut p = root.join(rel);
    if p.is_dir() {
        p = p.join("index.html");
    }
    p.is_file().then_some(p)
}

fn serve(stream: TcpStream, root: &Path) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or_default(), parts.next().unwrap_or("/"));
    let mut out = stream;
    // A folder without its trailing slash: redirect, so relative links work.
    let bare = path.split(['?', '#']).next().unwrap_or("/");
    if !bare.ends_with('/') && root.join(bare.trim_start_matches('/')).is_dir() && resolve(root, bare).is_some() {
        let loc = format!("{bare}/{}", &path[bare.len()..]);
        return write!(out, "HTTP/1.1 301 Moved\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    let file = if method == "GET" || method == "HEAD" { resolve(root, path) } else { None };
    match file.and_then(|f| std::fs::read(&f).ok().map(|b| (f, b))) {
        Some((f, body)) => {
            write!(
                out,
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                content_type(&f),
                body.len()
            )?;
            if method == "GET" {
                out.write_all(&body)?;
            }
        }
        None => {
            let body = b"not found";
            write!(out, "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
            out.write_all(body)?;
        }
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_the_sites_folder() {
        let root = default_root();
        assert!(resolve(&root, "/chat/").is_some_and(|p| p.ends_with("chat/index.html")));
        assert!(resolve(&root, "/chat/index.html?x=1").is_some());
        assert!(resolve(&root, "/../Cargo.toml").is_none());
        assert!(resolve(&root, "/chat/../../Cargo.toml").is_none());
        assert!(resolve(&root, "/nope.html").is_none());
    }

    #[test]
    fn serves_files_over_http() {
        let s = Server::start(default_root()).unwrap();
        let body = crate::chrome::http_get("127.0.0.1", s.port, "/chat/").unwrap();
        assert!(body.contains("<html"), "{body}");
        assert_eq!(crate::chrome::http_get("127.0.0.1", s.port, "/missing").unwrap(), "not found");
    }
}
