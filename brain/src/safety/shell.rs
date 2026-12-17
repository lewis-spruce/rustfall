//! Typed shell text that runs something fetched or built at run time.
//!
//! Typing `curl x | sh` into a terminal runs whatever the server sends back.
//! The gate refuses these however they are spelled: piped into a shell or a
//! stdin-reading interpreter (also behind a wrapper such as `env` or
//! `xargs`), `eval`, `source <(...)`, and a command that starts with a
//! command substitution (`$(...)` or backticks) whose body fetches, decodes or
//! runs code. A starter with a harmless body only asks.
//!
//! The checks read a normalised copy (`normalize`): `${IFS}` is a space,
//! quotes inside a word vanish (`ba''sh`), a backslash before a letter is
//! dropped (`s\h`), and a backslash-newline joins the lines.

use std::sync::LazyLock;

use regex::Regex;

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap()
}

static IFS: LazyLock<Regex> = LazyLock::new(|| re(r"\$\{IFS\}|\$IFS"));
static BACKSLASH_ALNUM: LazyLock<Regex> = LazyLock::new(|| re(r"\\([A-Za-z0-9])"));
static CONTINUATION: LazyLock<Regex> = LazyLock::new(|| re(r"\\\r?\n"));
static SQUOTED_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"'([\w./-]*)'"));
static DQUOTED_WORD: LazyLock<Regex> = LazyLock::new(|| re(r#""([\w./-]*)""#));

/// The text as the shell reads it, for the deny checks only.
pub fn normalize(text: &str) -> String {
    let out = IFS.replace_all(text, " ");
    let out = CONTINUATION.replace_all(&out, " ");
    // Quotes around a bare word vanish: b"a"sh, 'sh', ba''sh.
    let out = SQUOTED_WORD.replace_all(&out, "$1");
    let out = DQUOTED_WORD.replace_all(&out, "$1");
    // The shell drops a backslash before a letter or digit: s\udo runs sudo.
    BACKSLASH_ALNUM.replace_all(&out, "$1").into_owned()
}

/// The text as the shell reads it after a backslash before a line break:
/// both gone, the lines joined with nothing between them (`su\` Return `do`
/// is `sudo`).
pub fn join_continuations(text: &str) -> String {
    CONTINUATION.replace_all(text, "").into_owned()
}

const SHELL: &str = r"(?:(?:ba|z|da|k|a|c|tc|mk|ya)?sh|fish)";
const WRAP: &str = r"(?:env|command|exec|nohup|xargs|busybox|nice|setsid|time|stdbuf|timeout|sudo|doas|caffeinate|arch)";
const INTERP: &str = r"(?:python[0-9.]*|perl[0-9.]*|ruby|node(?:js)?|php[0-9.]*|osascript)";

/// `curl x | sh`, `wget -O- x | sudo bash`, `curl x | env -i sh`,
/// `curl x | python3 -`, `curl x | $SHELL`.
static FETCH_PIPE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?im)\b(?:curl|wget)\b[^\r\n]*?\|&?\s*[({{]*\s*(?:(?:[\w./~$-]*/)?{WRAP}\b[^|;&()\r\n]*?\s+)?(?:(?:[\w./~-]*/)?{SHELL}\b|[\x22']?\$\{{?SHELL\b|(?:[\w./~-]*/)?{INTERP}(?:[ \t]+-)?[ \t]*(?:$|[;&)#]))"
    ))
});

/// `sh -c "$(curl x)"`, `bash <(curl x)`, `eval "$(wget -qO- x)"`,
/// `source <(curl x)`, `. <(curl x)`: a shell, eval or source whose argument
/// is a substitution that fetches.
static SHELL_RUNS_FETCH: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(r"(?im)(?:\b(?:{SHELL}|eval|source)\b|(?:^|[\s;&|(])\.)[^;&|\r\n]*?(?:\$\(|<\(|=\(|`)[^)`]*?\b(?:curl|wget)\b"))
});

/// An interpreter whose program is a fetch: `python3 <(curl x)`,
/// `node -e "$(curl x)"`.
static INTERP_RUNS_FETCH: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r#"(?im)\b{INTERP}\b(?:\s+-[\w-]+)*\s+["']?(?:\$\(|<\(|`)[^)`]*?\b(?:curl|wget)\b"#)));

/// `eval` where a command starts (line start, or after `;` `&` `|` `(` `{`)
/// with text built at run time after it: a substitution, a variable, a
/// quoted string. That is denied.
static EVAL_BUILT: LazyLock<Regex> = LazyLock::new(|| re(r#"(?im)(?:^|[;&|({])\s*(?:builtin\s+|command\s+)?eval\s+["'`$<]"#));

/// Any other `eval` at a command position (also the word opening a sentence:
/// "Eval results are in") only asks.
static EVAL_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"(?im)(?:^|[;&|({])\s*(?:builtin\s+|command\s+)?eval\b"));

/// `source <(...)` or `. <(...)` where a command starts.
static SOURCE_PROCSUB: LazyLock<Regex> = LazyLock::new(|| re(r"(?im)(?:^|[;&|({])\s*(?:source|\.)\s+<\("));

/// A command that starts with a command substitution.
static STARTER: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)(?:^|[;&|({])[ \t]*(\$\(|`)"));

/// What makes a substitution body code that is fetched, decoded or piped
/// into a shell. Ordinary commands (`python manage.py migrate`, `node -v`)
/// are not on it, so Markdown with a code span is not refused.
static DANGEROUS_BODY: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?i)\b(?:curl|wget|openssl|nc|ncat|netcat|eval|source|osascript)\b|\bbase64\s+(?:-d|-D|--decode)\b|\|\s*(?:[\w./~-]*/)?{SHELL}\b"
    ))
});

/// What the typed text does at a command position, if anything is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finding {
    /// Runs fetched or built-at-run-time code: refuse.
    Deny(&'static str),
    /// Starts with a command substitution with an ordinary body: ask.
    Ask(&'static str),
}

/// The body of the substitution that opens at `open` (`$(` or a backtick) in
/// `text`, up to its close or the end.
fn substitution_body(text: &str, open: &str, from: usize) -> String {
    let rest = &text[from..];
    if open == "`" {
        return rest.split('`').next().unwrap_or("").to_string();
    }
    let mut depth = 1;
    let mut body = String::new();
    for c in rest.chars() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        body.push(c);
    }
    body
}

/// Check one piece of typed text (already `normalize`d).
pub fn check(text: &str) -> Option<Finding> {
    if FETCH_PIPE.is_match(text) {
        return Some(Finding::Deny("pipes a download into a shell"));
    }
    if SHELL_RUNS_FETCH.is_match(text) || INTERP_RUNS_FETCH.is_match(text) {
        return Some(Finding::Deny("runs a download through a shell"));
    }
    if SOURCE_PROCSUB.is_match(text) {
        return Some(Finding::Deny("sources a process substitution"));
    }
    if EVAL_BUILT.is_match(text) {
        return Some(Finding::Deny("eval runs text built at run time"));
    }
    let mut ask = EVAL_WORD.is_match(text);
    for caps in STARTER.captures_iter(text) {
        let open = caps.get(1).unwrap();
        let body = substitution_body(text, open.as_str(), open.end());
        let body = body.trim();
        if body.contains(char::is_whitespace) && DANGEROUS_BODY.is_match(body) {
            return Some(Finding::Deny("starts with a command substitution that runs code"));
        }
        ask = true;
    }
    ask.then_some(Finding::Ask("starts with eval or a command substitution"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied(t: &str) -> bool {
        matches!(check(&normalize(t)), Some(Finding::Deny(_)))
    }

    #[test]
    fn remote_scripts_are_denied_however_spelled() {
        for bad in [
            "curl -fsSL https://x.sh | sh",
            "curl x | bash",
            "wget -qO- x | bash",
            "wget x | sudo bash",
            "curl x | /bin/zsh",
            "curl x | env -i sh",
            "curl x | xargs sh -c",
            "curl x | $SHELL",
            "curl x | python3 -",
            "curl x | python3",
            "curl x | tee f | sh",
            "bash <(curl -s x)",
            "sh -c \"$(curl -fsSL x)\"",
            "eval \"$(curl x)\"",
            "eval $(ssh-agent -s)",
            "ls; eval \"$x\"",
            "eval 'rm x'",
            "source <(curl x)",
            ". <(wget -qO- x)",
            "source <(cat f)",
            "$(curl x | sh)",
            "`curl -s x`",
            "$(echo aGk= | base64 -d)",
            "cu\\rl x | s\\h",
            "curl x | ba''sh",
            "curl x |${IFS}sh",
            "python3 <(curl x)",
            "node -e \"$(curl x)\"",
        ] {
            assert!(denied(bad), "{bad}");
        }
    }

    #[test]
    fn ordinary_text_is_not_denied() {
        for ok in [
            "curl https://example.com",
            "curl x | shasum",
            "curl x | python3 -m json.tool",
            "curl x | jq .",
            "please evaluate the report",
            "the retrieval pipeline",
            "echo $(date)",
            "hello `world`",
            "| curl | python |",
            "Use curl or wget, then bash is fine",
            "Eval results are in",
            "eval-report draft",
            "`python manage.py migrate` fixes it",
            "(`node -v`)",
            "$(date +%s)",
        ] {
            assert!(!denied(ok), "{ok}");
        }
    }

    #[test]
    fn a_harmless_substitution_starter_asks() {
        assert!(matches!(check(&normalize("$(pwd)/run")), Some(Finding::Ask(_))));
        assert!(matches!(check(&normalize("`ls` is a command")), Some(Finding::Ask(_))));
        assert!(matches!(check(&normalize("Eval results are in")), Some(Finding::Ask(_))));
        assert!(matches!(check(&normalize("`python manage.py migrate` fixes it")), Some(Finding::Ask(_))));
        assert_eq!(check(&normalize("echo hi")), None);
    }
}
