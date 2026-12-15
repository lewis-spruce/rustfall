//! One error type for the brain. `kind` keeps the class name the messages
//! have always shown (`provider error: ProviderError: ...`).

use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub struct Error {
    pub kind: &'static str,
    pub message: String,
}

impl Error {
    pub fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Error { kind, message: message.into() }
    }
    pub fn value(message: impl Into<String>) -> Self {
        Error::new("ValueError", message)
    }
    pub fn runtime(message: impl Into<String>) -> Self {
        Error::new("RuntimeError", message)
    }
    pub fn timeout() -> Self {
        Error::new("TimeoutError", "")
    }
    /// A provider error: the message is scrubbed of keys as a backstop.
    pub fn provider(message: impl Into<String>) -> Self {
        Error::new("ProviderError", crate::redact::redact(&message.into()))
    }
    /// `TypeName: message`, as the CLI prints errors.
    pub fn described(&self) -> String {
        format!("{}: {}", self.kind, self.message)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T, E = Error> = std::result::Result<T, E>;
