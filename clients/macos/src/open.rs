//! `open "name"`: an app, a folder or a web address, the core's `Opener` seam.
//! Ported from `OpenTarget.swift` and `Executor.open`.
//!
//! [`resolve`] is pure (the file system is injected): absolute or `~` paths
//! resolve only to existing plain folders; names to a well-known home folder
//! ("downloads", "desktop") or to `<name>.app` in the usual application
//! folders, case-insensitively. [`MacOpener`] opens apps and folders with
//! `/usr/bin/open` (folders always in Finder; `-g` keeps them in the
//! background). A name that is neither, but reads as a web address, opens
//! in the default browser ([`web_address`]). With a target app only that app
//! may be opened, never a folder or a web address.

/// What a name means on this Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    Folder(String),
    App(String),
    Web(String),
}

/// `text` as an `http(s)://` URL, or None. A bare `host[/path]` becomes
/// `https://`; any other scheme, credentials, a port, whitespace, control
/// characters or a leading `-` are refused. The host needs a dot, only ASCII
/// letters, digits, `-` and `.`, and a letters-only top level other than
/// `app` (a missing `Foo.app` is an app, not a site).
pub fn web_address(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() || t.starts_with('-') || text.chars().any(|c| c.is_control() || c == '\\') || t.contains(char::is_whitespace)
    {
        return None;
    }
    let low = t.to_ascii_lowercase();
    let (scheme, rest) = if low.starts_with("https://") {
        ("https", &t[8..])
    } else if low.starts_with("http://") {
        ("http", &t[7..])
    } else if t.contains("://") || t.contains(':') {
        return None;
    } else {
        ("https", t)
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, tail) = rest.split_at(end);
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    let ok_label = |l: &&str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    let tld = labels.last()?;
    if labels.len() < 2
        || host.len() > 253
        || !labels.iter().all(ok_label)
        || !tld.chars().all(|c| c.is_ascii_alphabetic())
        || *tld == "app"
        || !tail.chars().all(|c| c.is_ascii_graphic())
        || tail.contains('@')
    {
        return None;
    }
    Some(format!("{scheme}://{host}{tail}"))
}

/// Spoken folder names: a path under the home folder ("" = home), or absolute.
pub const FOLDERS: [(&str, &str); 10] = [
    ("home", ""),
    ("home folder", ""),
    ("desktop", "Desktop"),
    ("documents", "Documents"),
    ("downloads", "Downloads"),
    ("pictures", "Pictures"),
    ("music", "Music"),
    ("movies", "Movies"),
    ("public", "Public"),
    ("applications", "/Applications"),
];

pub fn app_directories(home: &str) -> Vec<String> {
    let mut dirs: Vec<String> =
        ["/Applications", "/Applications/Utilities", "/System/Applications", "/System/Applications/Utilities"]
            .map(String::from)
            .into();
    dirs.push(format!("{home}/Applications"));
    dirs
}

/// `.` and `..` resolved, repeated slashes dropped (NSString `standardizingPath`).
fn standardize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

/// - `is_folder`: true when `path` is an existing plain folder (not a package).
/// - `list`: the entry names of a directory.
pub fn resolve(
    name: &str,
    home: &str,
    is_folder: &dyn Fn(&str) -> bool,
    list: &dyn Fn(&str) -> Vec<String>,
) -> Option<OpenTarget> {
    let n = name.trim();
    if n.is_empty() || n.contains('\0') {
        return None;
    }
    if n.starts_with('/') || n == "~" || n.starts_with("~/") {
        let raw = match n.strip_prefix('~') {
            Some(rest) => format!("{home}{rest}"),
            None => n.to_string(),
        };
        let path = standardize(&raw);
        return is_folder(&path).then_some(OpenTarget::Folder(path));
    }
    let low = n.to_lowercase();
    if let Some((_, sub)) = FOLDERS.iter().find(|(k, _)| *k == low) {
        let path = if sub.starts_with('/') {
            sub.to_string()
        } else if sub.is_empty() {
            home.to_string()
        } else {
            format!("{home}/{sub}")
        };
        if is_folder(&path) {
            return Some(OpenTarget::Folder(path));
        }
    }
    if n.contains('/') {
        return None;
    }
    let find = |low: &str| {
        let want = if low.ends_with(".app") { low.to_string() } else { format!("{low}.app") };
        app_directories(home).into_iter().find_map(|dir| {
            let hit = list(&dir).into_iter().find(|e| e.to_lowercase() == want)?;
            Some(OpenTarget::App(format!("{dir}/{hit}")))
        })
    };
    // "docker app", "zen browser": the name without its spoken kind.
    find(&low).or_else(|| {
        let short = [" app", " application", " browser"].iter().find_map(|s| low.strip_suffix(s))?.trim();
        (!short.is_empty()).then(|| find(short)).flatten()
    })
}

/// App names of web browsers, lowercase, for an app found by path or name
/// before it runs (its bundle id is not known then). Pure.
const BROWSER_APPS: &[&str] = &[
    "safari",
    "google chrome",
    "chromium",
    "firefox",
    "firefox developer edition",
    "zen",
    "zen browser",
    "arc",
    "brave browser",
    "microsoft edge",
    "opera",
    "vivaldi",
    "orion",
    "librewolf",
    "waterfox",
    "floorp",
];

/// Is the app bundle at `path` a web browser, by its name (`Zen.app`)?
pub fn is_browser_app(path: &str) -> bool {
    let stem = standardize(path);
    let stem = stem.rsplit('/').next().unwrap_or_default();
    let stem = stem.strip_suffix(".app").unwrap_or(stem).to_lowercase();
    BROWSER_APPS.contains(&stem.as_str())
}

/// Whether the app at `path` is the target: the running target's own bundle,
/// or a bundle named like the target (`FixtureApp.app` for "FixtureApp").
pub fn is_target_app(path: &str, target_name: &str, target_bundle: Option<&str>) -> bool {
    let path = standardize(path);
    if target_bundle.is_some_and(|b| standardize(b) == path) {
        return true;
    }
    let stem = path.rsplit('/').next().unwrap_or_default();
    let stem = stem.strip_suffix(".app").unwrap_or(stem);
    !target_name.is_empty() && stem.eq_ignore_ascii_case(target_name)
}

#[cfg(target_os = "macos")]
pub use mac::MacOpener;

#[cfg(target_os = "macos")]
mod mac {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use rustfall_client_core::backend::{OpenHow, OpenKind, Opener};
    use rustfall_client_core::privacy::TargetBinding;

    use super::*;
    use crate::sys;

    /// Opens apps, folders and web addresses on this Mac. Nothing opens for `OpenHow::Resolve`.
    pub struct MacOpener {
        /// The target's name, as the user picked it.
        pub target_name: String,
        /// Told which app was brought forward, for the keys that follow.
        pub front: sys::FrontHint,
    }

    /// The name the brain uses for "a browser, whichever the user has".
    const DEFAULT_BROWSER: &str = "default browser";

    /// The browser in front now (so a new tab opens beside what is on screen),
    /// else the default one. Its bundle path.
    fn browser_path() -> Option<String> {
        let own = std::process::id() as i32;
        sys::frontmost_app()
            .filter(|a| a.pid != own && a.bundle_id.as_deref().is_some_and(sys::is_browser))
            .and_then(|a| a.bundle_path)
            .or_else(sys::default_browser_path)
    }

    fn home() -> String {
        std::env::var("HOME").unwrap_or_default()
    }

    fn is_folder(p: &str) -> bool {
        std::fs::metadata(p).is_ok_and(|m| m.is_dir()) && !sys::is_package(p)
    }

    fn list(dir: &str) -> Vec<String> {
        std::fs::read_dir(dir).map(|rd| rd.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect()).unwrap_or_default()
    }

    impl MacOpener {
        /// Bring the browser to the front, even in background mode: the user
        /// asked to watch, and the keys that follow must reach it. Waits
        /// (bounded) until its window is in front; else an error, and the
        /// script stops before it types into the wrong app.
        fn open_browser(&mut self, target: Option<TargetBinding>, how: OpenHow) -> Result<OpenKind, String> {
            if target.is_some() {
                return Err("off_target_app".into());
            }
            let path = browser_path().ok_or("open_not_found")?;
            self.bring_browser_forward(&path, how)
        }

        /// The browser at `path`, in front and noted for the keys that follow.
        fn bring_browser_forward(&mut self, path: &str, how: OpenHow) -> Result<OpenKind, String> {
            let path = path.to_string();
            if how == OpenHow::Resolve {
                return Ok(OpenKind::App);
            }
            let status = Command::new("/usr/bin/open")
                .arg("-a")
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|_| "open_failed")?;
            if !status.success() {
                return Err("open_failed".into());
            }
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                // Looked up each time: a browser that was not running has no entry at first.
                let running = sys::running_apps().into_iter().find(|a| a.bundle_path.as_deref() == Some(path.as_str()));
                if let Some(app) = running
                    && sys::front_window_pid() == Some(app.pid)
                {
                    self.front.set(Some((app.pid, Instant::now())));
                    // Let the window finish coming up before the first key.
                    std::thread::sleep(Duration::from_millis(250));
                    return Ok(OpenKind::App);
                }
                if Instant::now() >= deadline {
                    return Err("open_timeout: the browser did not come to the front".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    impl MacOpener {
        /// Remember the app at `path` as where keys go next, once it runs (bounded wait).
        fn note_opened(&mut self, path: &str) {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(app) = sys::running_apps().into_iter().find(|a| a.bundle_path.as_deref() == Some(path)) {
                    self.front.set(Some((app.pid, Instant::now())));
                    return;
                }
                if Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    impl Opener for MacOpener {
        fn open(&mut self, name: &str, target: Option<TargetBinding>, how: OpenHow) -> Result<OpenKind, String> {
            if name.eq_ignore_ascii_case(DEFAULT_BROWSER) {
                return self.open_browser(target, how);
            }
            let found = resolve(name, &home(), &is_folder, &list).or_else(|| {
                // A running app by name or bundle id (not a path).
                (!name.starts_with('/') && !name.starts_with('~'))
                    .then(|| sys::find_app(name))
                    .flatten()
                    .and_then(|a| a.bundle_path)
                    .map(OpenTarget::App)
            });
            let found = found.or_else(|| web_address(name).map(OpenTarget::Web)).ok_or("open_not_found")?;
            let kind = match &found {
                OpenTarget::App(path) => {
                    if let Some(t) = target {
                        let bundle = sys::find_app(&t.pid.to_string()).and_then(|a| a.bundle_path);
                        if !is_target_app(path, &self.target_name, bundle.as_deref()) {
                            return Err("off_target_app".into());
                        }
                    }
                    OpenKind::App
                }
                OpenTarget::Folder(_) | OpenTarget::Web(_) if target.is_some() => return Err("off_target_app".into()),
                OpenTarget::Folder(_) => OpenKind::Folder,
                OpenTarget::Web(_) => OpenKind::Web,
            };
            if how == OpenHow::Resolve {
                return Ok(kind);
            }
            // A browser named as an app (`open "Zen"`) is brought forward like
            // `open "default browser"`: the user watches it, and the keys that
            // follow must reach it (Firefox-family browsers drop keys sent to
            // them in the back). `open -g` would leave another app in front.
            if let (OpenTarget::App(path), None) = (&found, target) {
                if is_browser_app(path) {
                    return self.bring_browser_forward(path, how);
                }
            }
            let mut cmd = Command::new("/usr/bin/open");
            if how == OpenHow::Background {
                cmd.arg("-g");
            }
            match &found {
                OpenTarget::App(path) => cmd.arg("-a").arg(path),
                // A folder only ever shows in Finder, never in its default handler.
                OpenTarget::Folder(path) => cmd.args(["-a", "Finder"]).arg(path),
                // `-u`: always a URL for the default browser, never a file or an option.
                OpenTarget::Web(url) => cmd.arg("-u").arg(url),
            };
            let mut child =
                cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|_| "open_failed")?;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => {
                        // Keys with no target go to the app just opened, not to
                        // whichever app happens to be in front.
                        if let (OpenTarget::App(path), None) = (&found, target) {
                            self.note_opened(path);
                        }
                        return Ok(kind);
                    }
                    Ok(Some(_)) | Err(_) => return Err("open_failed".into()),
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        return Err("open_timeout".into());
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/home/tester";

    #[test]
    fn browsers_are_told_by_app_name() {
        for p in
            ["/Applications/Zen.app", "/Applications/Safari.app", "/Applications/Google Chrome.app", "/Applications/Firefox.app"]
        {
            assert!(is_browser_app(p), "{p}");
        }
        for p in [
            "/Applications/Slack.app",
            "/Applications/Notes.app",
            "/Applications/Zenmap.app",
            "/Applications/Archive Utility.app",
        ] {
            assert!(!is_browser_app(p), "{p}");
        }
    }

    fn fs(path: &str) -> bool {
        ["/home/tester", "/home/tester/Downloads", "/Applications", "/tmp/work"].contains(&path)
    }

    fn list(dir: &str) -> Vec<String> {
        match dir {
            "/Applications" => vec!["Safari.app".into(), "FixtureApp.app".into(), "Notes".into()],
            "/System/Applications/Utilities" => vec!["Terminal.app".into()],
            _ => vec![],
        }
    }

    #[test]
    fn names_resolve_to_folders_and_apps_only() {
        let r = |n: &str| resolve(n, HOME, &fs, &list);
        assert_eq!(r("Downloads"), Some(OpenTarget::Folder("/home/tester/Downloads".into())));
        assert_eq!(r("home"), Some(OpenTarget::Folder(HOME.into())));
        assert_eq!(r("~/Downloads/../Downloads"), Some(OpenTarget::Folder("/home/tester/Downloads".into())));
        assert_eq!(r("/tmp//work/"), Some(OpenTarget::Folder("/tmp/work".into())));
        assert_eq!(r("safari"), Some(OpenTarget::App("/Applications/Safari.app".into())));
        assert_eq!(r("Terminal.app"), Some(OpenTarget::App("/System/Applications/Utilities/Terminal.app".into())));
        for none in ["", "Notes", "Music", "/etc/passwd", "a/b", "nothing"] {
            assert_eq!(r(none), None, "{none}");
        }
    }

    #[test]
    fn app_names_are_forgiving() {
        let list = |dir: &str| match dir {
            "/Applications" => vec!["Docker.app".to_string(), "Zen.app".into()],
            _ => vec![],
        };
        let r = |n: &str| resolve(n, HOME, &fs, &list);
        for n in ["docker", "Docker", "docker app", "Docker Application", "DOCKER.app"] {
            assert_eq!(r(n), Some(OpenTarget::App("/Applications/Docker.app".into())), "{n}");
        }
        for n in ["zen", "zen browser", "Zen Browser"] {
            assert_eq!(r(n), Some(OpenTarget::App("/Applications/Zen.app".into())), "{n}");
        }
        for n in [" app", "app", "browser", "docker desktop"] {
            assert_eq!(r(n), None, "{n}");
        }
    }

    #[test]
    fn web_addresses_are_http_only() {
        let w = |t: &str| web_address(t);
        assert_eq!(w("lichess.org").as_deref(), Some("https://lichess.org"));
        assert_eq!(w("Lichess.ORG.").as_deref(), Some("https://lichess.org"));
        assert_eq!(w("https://lichess.org/analysis").as_deref(), Some("https://lichess.org/analysis"));
        assert_eq!(w("HTTP://www.example.co.uk/a?b=c#d").as_deref(), Some("http://www.example.co.uk/a?b=c#d"));
        assert_eq!(w("example.com/search?q=a%20b").as_deref(), Some("https://example.com/search?q=a%20b"));
        for bad in [
            "",
            "lichess",
            "Safari",
            "Downloads",
            "Downloads/a.pdf",
            "../x.d",
            "/etc/passwd",
            "~/x.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "vscode://x.y/z",
            "ftp://example.com",
            "https://lichess.org@evil.com",
            "user:pw@example.com",
            "user@example.com",
            "example.com/a@b",
            "example.com:8080",
            "https://example.com:443/",
            "https://",
            "https:///x",
            "-a.com",
            "--args",
            "exa mple.com",
            "example.com/a b",
            "example.com\n",
            "example.com\\x",
            "ex%61mple.com",
            "exa_mple.com",
            "-x.com",
            "x-.com",
            "a..com",
            ".com",
            "127.0.0.1",
            "http://192.168.0.1/",
            "bücher.de",
            "example.com/ä",
        ] {
            assert_eq!(w(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_the_target_app_counts_as_the_target() {
        assert!(is_target_app("/Applications/FixtureApp.app", "fixtureapp", None));
        assert!(is_target_app("/Applications/Other.app", "Fixture", Some("/Applications/Other.app")));
        assert!(!is_target_app("/Applications/Safari.app", "FixtureApp", Some("/Applications/FixtureApp.app")));
        assert!(!is_target_app("/Applications/.app", "", None));
    }
}
