//! Web addresses: what `open "..."` and the address bar accept.

/// `text` as an `http(s)://` URL, or None: the same rules as the macOS
/// client's opener. A bare `host[/path]` becomes `https://`; other schemes,
/// credentials, ports, whitespace and IP hosts are refused.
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

/// What the address bar loads for `text`: a web address, a loopback URL
/// (the mock sites), or a web search, like a browser's omnibox.
pub fn omnibox(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(url) = web_address(t) {
        return Some(url);
    }
    for local in ["http://127.0.0.1:", "http://localhost:", "127.0.0.1:", "localhost:"] {
        if t.starts_with(local) && !t.contains(char::is_whitespace) {
            return Some(if t.starts_with("http") { t.to_string() } else { format!("http://{t}") });
        }
    }
    let q: String = t
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    Some(format!("https://duckduckgo.com/?q={q}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_addresses_are_http_only() {
        assert_eq!(web_address("lichess.org").as_deref(), Some("https://lichess.org"));
        assert_eq!(web_address("https://lichess.org/analysis").as_deref(), Some("https://lichess.org/analysis"));
        for bad in ["", "lichess", "Chromium", "file:///etc/passwd", "javascript:alert(1)", "example.com:8080", "127.0.0.1"] {
            assert_eq!(web_address(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_address_bar_loads_sites_local_urls_and_searches() {
        assert_eq!(omnibox("lichess.org").as_deref(), Some("https://lichess.org"));
        assert_eq!(omnibox("127.0.0.1:8080/chat/").as_deref(), Some("http://127.0.0.1:8080/chat/"));
        assert_eq!(omnibox("chess vs computer").as_deref(), Some("https://duckduckgo.com/?q=chess+vs+computer"));
        assert_eq!(omnibox("  "), None);
    }
}
