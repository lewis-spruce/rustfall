//! Accessibility (AX) elements as the planner sees them. Reading them is
//! `crate::host::ax_chain`; secure text fields are never read.

use crate::pyfmt::{py_repr, take_chars};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AxElement {
    pub role: String,
    pub subrole: String,
    pub title: String,
    pub description: String,
    pub value: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Roles and subroles whose value is a secret.
pub fn is_secure(role: &str, subrole: &str) -> bool {
    role == "AXSecureTextField" || subrole == "AXSecureTextField"
}

impl AxElement {
    pub fn label(&self) -> String {
        let name = [&self.title, &self.description, &self.value].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
        let name = take_chars(&name.replace('\n', " "), 60).to_string();
        let role = self.role.strip_prefix("AX").unwrap_or(&self.role);
        let role = if role.is_empty() { "element" } else { role };
        format!("{role} {}", py_repr(&name)).trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_prefers_title_and_drops_ax() {
        let e = AxElement { role: "AXButton".into(), title: "Send\nnow".into(), ..Default::default() };
        assert_eq!(e.label(), "Button 'Send now'");
        assert_eq!(AxElement::default().label(), "element ''");
        assert!(is_secure("AXTextField", "AXSecureTextField"));
    }
}
