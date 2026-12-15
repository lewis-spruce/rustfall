//! Environment lookups behind a trait, so config, key and redaction logic is
//! testable without mutating the process environment.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

pub trait Env: Send + Sync {
    fn var(&self, key: &str) -> Option<String>;
    fn vars(&self) -> Vec<(String, String)>;
    fn home(&self) -> PathBuf;
    fn cwd(&self) -> PathBuf;
}

pub type EnvRef = Arc<dyn Env>;

/// The real process environment.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
    fn vars(&self) -> Vec<(String, String)> {
        std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
    }
    fn home(&self) -> PathBuf {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
    fn cwd(&self) -> PathBuf {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }
}

pub fn process() -> EnvRef {
    Arc::new(ProcessEnv)
}

/// A fixed environment for tests.
#[derive(Debug, Default, Clone)]
pub struct MapEnv {
    pub vars: BTreeMap<String, String>,
    pub home: PathBuf,
    pub cwd: PathBuf,
}

impl MapEnv {
    pub fn new(pairs: &[(&str, &str)]) -> Self {
        MapEnv {
            vars: pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            home: PathBuf::from("/nonexistent-home"),
            cwd: PathBuf::from("/nonexistent-cwd"),
        }
    }
    pub fn set(&mut self, k: &str, v: &str) {
        self.vars.insert(k.into(), v.into());
    }
    pub fn arc(self) -> EnvRef {
        Arc::new(self)
    }
}

impl Env for MapEnv {
    fn var(&self, key: &str) -> Option<String> {
        self.vars.get(key).cloned()
    }
    fn vars(&self) -> Vec<(String, String)> {
        self.vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
    fn home(&self) -> PathBuf {
        self.home.clone()
    }
    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
}

/// `strerror` text of an IO error, without Rust's " (os error N)" suffix.
pub fn strerror(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.rfind(" (os error ") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}
