//! Task suites: what to ask, where to start, and how to judge the result.
//!
//! ```json
//! { "tasks": [ {
//!     "name": "chat-dm-priya",
//!     "start_url": "/chat/",
//!     "task": "send a slack message to Priya saying the deploy is done",
//!     "check": "return dms('priya').some(m => /deploy is done/i.test(m.text))",
//!     "timeout_s": 240
//! } ] }
//! ```
//!
//! `start_url` starting with `/` is on the mock site server. `check` is
//! JavaScript run in the page when the task ends: an expression, or a
//! function body when it contains `return`. It may be async. A boolean
//! decides; an object `{ "pass": bool, "detail": "..." }` also explains.
//! The model's own "done" never counts.
//!
//! A question's task may judge the answer instead, or as well:
//! `answer_check` is a JavaScript regular expression (case-insensitive)
//! matched against what the brain said and its done summaries, and
//! `answer_reject`, when given, must not match (a hedge naming the wrong
//! candidates as well). A task needs a `check`, an `answer_check`, or both.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Suite {
    #[serde(default)]
    pub name: Option<String>,
    pub tasks: Vec<Task>,
}

fn default_timeout() -> u64 {
    240
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Task {
    pub name: String,
    /// The request sent to the brain, as a user would type it.
    pub task: String,
    pub start_url: String,
    /// JavaScript judging the page; empty for an answer-only task.
    #[serde(default)]
    pub check: String,
    /// A regular expression the brain's answer must match.
    #[serde(default)]
    pub answer_check: Option<String>,
    /// A regular expression the brain's answer must not match.
    #[serde(default)]
    pub answer_reject: Option<String>,
    /// JavaScript run once the start page has loaded, before the session;
    /// the page is then reloaded, so state it stores is what the site loads.
    #[serde(default)]
    pub setup: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_s: u64,
    /// A stretch goal: reported, but apart from the main score.
    #[serde(default)]
    pub stretch: bool,
    /// Needs the internet (a real site).
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub notes: Option<String>,
}

/// The suite that ships with the crate.
pub fn default_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("suites/default.json")
}

/// A shipped suite by name (`default`, `hard`), or a path.
pub fn named_path(name: &str) -> PathBuf {
    let shipped = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("suites").join(format!("{name}.json"));
    if !name.contains(['/', '.']) && shipped.is_file() { shipped } else { PathBuf::from(name) }
}

/// JavaScript that matches the answer against the task's answer regexes:
/// `{ pass, detail }`. A regex that does not compile fails the task.
pub fn answer_expression(answer: &str, check: &str, reject: Option<&str>) -> String {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(() => {{ const a = {}; let ok, bad; try {{ ok = new RegExp({}, 'i').test(a); bad = {} !== null && new RegExp({}, 'i').test(a); }} \
         catch (e) {{ return {{ pass: false, detail: 'bad answer regex: ' + e.message }}; }} \
         return {{ pass: ok && !bad, detail: bad ? 'the answer also matches the reject pattern' : ok ? 'answer matches' : 'answer does not match' }}; }})()",
        q(answer),
        q(check),
        reject.map_or("null".into(), q),
        q(reject.unwrap_or("")),
    )
}

pub fn load(path: &Path) -> Result<Suite, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read suite {}: {e}", path.display()))?;
    let suite: Suite = serde_json::from_str(&text).map_err(|e| format!("bad suite {}: {e}", path.display()))?;
    let mut names: Vec<&str> = suite.tasks.iter().map(|t| t.name.as_str()).collect();
    names.sort();
    if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
        return Err(format!("suite {} names task {} twice", path.display(), w[0]));
    }
    if let Some(t) = suite
        .tasks
        .iter()
        .find(|t| t.name.is_empty() || !t.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    {
        return Err(format!("task name {:?} must be letters, digits, - and _", t.name));
    }
    if let Some(t) = suite.tasks.iter().find(|t| t.check.trim().is_empty() && t.answer_check.is_none()) {
        return Err(format!("task {} needs a check or an answer_check", t.name));
    }
    Ok(suite)
}

impl Task {
    /// The start page: on the mock site server for a `/path`.
    pub fn url(&self, site_base: &str) -> String {
        if self.start_url.starts_with('/') { format!("{site_base}{}", self.start_url) } else { self.start_url.clone() }
    }
}

/// The check wrapped as one async expression for `Runtime.evaluate`.
pub fn check_expression(check: &str) -> String {
    let body = if check.contains("return") { check.to_string() } else { format!("return ({check});") };
    format!("(async () => {{ {body} }})()")
}

/// A check's value as pass or fail, with what it said.
pub fn verdict(v: &Value) -> (bool, String) {
    match v {
        Value::Bool(b) => (*b, String::new()),
        Value::Object(o) if o.contains_key("pass") => {
            let detail = match o.get("detail") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
            (truthy(&o["pass"]), detail)
        }
        other => (truthy(other), other.to_string()),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn checks_are_expressions_or_bodies() {
        assert_eq!(check_expression("location.pathname === '/x'"), "(async () => { return (location.pathname === '/x'); })()");
        assert_eq!(check_expression("const a = 1; return a === 1"), "(async () => { const a = 1; return a === 1 })()");
    }

    #[test]
    fn verdicts_read_booleans_objects_and_truthiness() {
        assert_eq!(verdict(&json!(true)), (true, String::new()));
        assert_eq!(verdict(&json!({"pass": false, "detail": "no DM to Priya"})), (false, "no DM to Priya".into()));
        assert_eq!(verdict(&json!({"pass": 1, "detail": {"n": 2}})), (true, "{\"n\":2}".into()));
        assert!(!verdict(&Value::Null).0);
        assert!(!verdict(&json!("")).0 && verdict(&json!("x")).0);
        assert!(!verdict(&json!(0)).0);
    }

    #[test]
    fn the_shipped_suite_loads_and_points_at_real_sites() {
        let suite = load(&default_path()).unwrap();
        assert!(suite.tasks.len() >= 5);
        for t in &suite.tasks {
            if t.start_url.starts_with('/') {
                assert!(crate::sites::resolve(&crate::sites::default_root(), &t.start_url).is_some(), "{}", t.name);
            }
        }
        assert!(suite.tasks.iter().any(|t| t.stretch));
        assert_eq!(named_path("default"), default_path());
        assert_eq!(
            Task { start_url: "/chat/".into(), ..suite.tasks[0].clone() }.url("http://127.0.0.1:9"),
            "http://127.0.0.1:9/chat/"
        );
    }

    #[test]
    fn the_hard_suite_loads_with_answer_checks_and_real_sites() {
        let suite = load(&named_path("hard")).unwrap();
        assert!(suite.tasks.len() >= 10);
        for t in &suite.tasks {
            if t.start_url.starts_with('/') {
                assert!(crate::sites::resolve(&crate::sites::default_root(), &t.start_url).is_some(), "{}", t.name);
            }
        }
        assert!(suite.tasks.iter().any(|t| t.answer_check.is_some() && t.check.is_empty()));
        assert!(suite.tasks.iter().any(|t| t.answer_check.is_some() && !t.check.is_empty() && t.online));
        assert!(suite.tasks.iter().any(|t| t.setup.is_some()));
    }

    #[test]
    fn a_task_needs_a_check_or_an_answer_check() {
        let dir = std::env::temp_dir().join(format!("rf-suite-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("s.json");
        std::fs::write(&f, r#"{"tasks": [{"name": "q", "task": "t", "start_url": "/", "answer_check": "x"}]}"#).unwrap();
        assert!(load(&f).is_ok());
        std::fs::write(&f, r#"{"tasks": [{"name": "q", "task": "t", "start_url": "/"}]}"#).unwrap();
        assert!(load(&f).unwrap_err().contains("needs a check"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn answer_expressions_quote_what_they_match() {
        let js = answer_expression("it's \"1,410 m\"", "1,?410", Some("km"));
        assert!(js.contains(r#"const a = "it's \"1,410 m\"""#), "{js}");
        assert!(js.contains(r#"new RegExp("1,?410", 'i')"#) && js.contains(r#""km" !== null"#), "{js}");
        assert!(answer_expression("a", "b", None).contains("null !== null"));
    }
}
