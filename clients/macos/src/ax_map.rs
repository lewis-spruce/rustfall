//! macOS accessibility elements to the core's normalized nodes, and the
//! re-check before acting. Pure: the real reader ([`crate::ax`]) reads these
//! fields with the Accessibility API from the bound target only and hands
//! them here, so the role mapping and the privacy rules are tested on any OS.
//! Ported from `AXSearch` (LiveSupport.swift), `ElementReader` (Elements.swift)
//! and `ElementSnapshot`/`ElementCheck` (ElementTable.swift).

use freefall_client_core::privacy::{AxNode, TargetBinding};

use crate::geometry::ShotMapping;

/// Text roles: typed into, and never walked below.
pub const TEXT_ROLES: [&str; 4] = ["AXTextField", "AXTextArea", "AXSearchField", "AXComboBox"];
/// Roles pressed with AXPress.
pub const PRESS_ROLES: [&str; 10] = [
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXMenuItem",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXDisclosureTriangle",
    "AXMenuBarItem",
    "AXTab",
];
/// Values are cut to this many characters, like the Swift reader.
pub const MAX_VALUE_CHARS: usize = 120;

/// A password field: NSSecureTextField reports role AXTextField with subrole
/// AXSecureTextField. Its value and everything under it are never read.
pub fn is_secure(role: &str, subrole: &str) -> bool {
    role == "AXSecureTextField" || subrole == "AXSecureTextField"
}

pub fn is_text(role: &str) -> bool {
    TEXT_ROLES.contains(&role)
}

/// An AX role (and subrole) to the core's normalized role.
pub fn role(ax_role: &str, subrole: &str) -> &'static str {
    match ax_role {
        "AXButton" | "AXMenuButton" | "AXPopUpButton" | "AXDisclosureTriangle" => "button",
        "AXTextField" | "AXTextArea" | "AXSearchField" | "AXSecureTextField" => "field",
        "AXComboBox" => "combobox",
        "AXLink" => "link",
        "AXTab" => "tab",
        "AXRadioButton" if subrole == "AXTabButton" => "tab",
        "AXRadioButton" => "radio",
        "AXMenuItem" | "AXMenuBarItem" => "menuitem",
        "AXCell" => "cell",
        "AXRow" => "row",
        "AXCheckBox" => "checkbox",
        "AXSlider" | "AXIncrementor" => "slider",
        "AXStaticText" => "text",
        "AXImage" => "image",
        "AXWindow" | "AXSheet" => "window",
        _ => "group",
    }
}

/// One element as the reader saw it. Frame in global points.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AxRaw {
    pub role: String,
    pub subrole: String,
    pub title: String,
    /// AXDescription.
    pub description: String,
    /// AXPlaceholderValue.
    pub placeholder: String,
    /// AXIdentifier.
    pub identifier: String,
    /// AXValue; the reader never reads it for a secure field.
    pub value: Option<String>,
    pub enabled: bool,
    pub frame: Option<[f64; 4]>,
    pub pid: i32,
    pub children: Vec<AxRaw>,
}

/// Rect for nodes that must never be listed (no frame, or too small): its
/// centre is off every frame, so the core drops it but still walks its children.
const OFF_FRAME: [i64; 4] = [-100, -100, 0, 0];

fn some(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_string())
}

/// Map one element and its subtree. `owner` answers the app instance of a
/// pid (its start time), so a node of any other process is dropped by the core.
pub fn to_ax(a: &AxRaw, m: &ShotMapping, owner: &dyn Fn(i32) -> Option<TargetBinding>) -> AxNode {
    let secure = is_secure(&a.role, &a.subrole);
    let value = if secure {
        None
    } else {
        a.value
            .as_deref()
            .filter(|v| !v.is_empty())
            .map(|v| v.chars().take(MAX_VALUE_CHARS).collect())
    };
    let (title, label, placeholder, id) = (
        some(&a.title),
        some(&a.description),
        some(&a.placeholder),
        some(&a.identifier),
    );
    // Unnamed elements are not listed (the brain cannot refer to them); their children are.
    let named = secure
        || title.is_some()
        || label.is_some()
        || placeholder.is_some()
        || id.is_some()
        || value.is_some();
    let rect = match a.frame {
        Some(f) if f[2] > 1.0 && f[3] > 1.0 => m.rect_to_shot(f),
        _ => OFF_FRAME,
    };
    AxNode {
        role: if named {
            role(&a.role, &a.subrole).to_string()
        } else {
            "group".into()
        },
        title,
        label,
        placeholder,
        id,
        value,
        enabled: a.enabled,
        secure,
        owner: owner(a.pid),
        rect,
        children: if secure || is_text(&a.role) {
            Vec::new()
        } else {
            a.children.iter().map(|c| to_ax(c, m, owner)).collect()
        },
        // `MacAccessibility::tree` puts the AX handle on each node.
        handle: None,
    }
}

/// What is remembered about an element when it is listed, and read again
/// right before acting on it.
#[derive(Debug, Clone, PartialEq)]
pub struct ElementSnapshot {
    pub role: String,
    /// Title, description, placeholder and identifier joined: what the
    /// element is called. Not its value, so typing does not make it stale.
    pub name: String,
    /// Global points: x, y, w, h.
    pub frame: [f64; 4],
    pub enabled: bool,
    pub pid: i32,
}

impl ElementSnapshot {
    pub fn of(a: &AxRaw) -> Option<ElementSnapshot> {
        let frame = a.frame?;
        if a.role.is_empty() {
            return None;
        }
        let name = [
            a.title.as_str(),
            &a.description,
            &a.placeholder,
            &a.identifier,
        ]
        .join("\u{1F}");
        Some(ElementSnapshot {
            role: a.role.clone(),
            name,
            frame,
            enabled: a.enabled,
            pid: a.pid,
        })
    }
    pub fn center(&self) -> (f64, f64) {
        (
            self.frame[0] + self.frame[2] / 2.0,
            self.frame[1] + self.frame[3] / 2.0,
        )
    }
}

/// Frames may differ by this much (points) from rounding alone.
pub const TOLERANCE_PT: f64 = 1.0;

/// None when `now` is still the element listed as `then`; otherwise why not
/// (reported as `stale_target`).
pub fn changed(then: &ElementSnapshot, now: Option<&ElementSnapshot>) -> Option<&'static str> {
    let Some(now) = now else {
        return Some("element gone");
    };
    if now.pid != then.pid {
        return Some("element in another process");
    }
    if now.role != then.role {
        return Some("role changed");
    }
    if now.name != then.name {
        return Some("label changed");
    }
    if (0..4).any(|i| (now.frame[i] - then.frame[i]).abs() > TOLERANCE_PT) {
        return Some("frame changed");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::DisplayGeometry;
    use freefall_client_core::privacy::element_table;

    const APP: TargetBinding = TargetBinding {
        pid: 10,
        start_time: 99,
    };

    fn el(role: &str, title: &str, pid: i32, frame: [f64; 4]) -> AxRaw {
        AxRaw {
            role: role.into(),
            title: title.into(),
            enabled: true,
            pid,
            frame: Some(frame),
            ..Default::default()
        }
    }

    #[test]
    fn maps_roles_and_never_lists_secure_fields_or_other_processes() {
        // A 400x300 pt window at 100,100 on a 1x display; frames 1:1 with points.
        let area = DisplayGeometry {
            id: 1,
            x: 100.0,
            y: 100.0,
            width_pt: 400.0,
            height_pt: 300.0,
            scale: 1.0,
        };
        let m = ShotMapping::new(400, 300, area);
        let mut pw = el("AXTextField", "Password", 10, [100.0, 140.0, 100.0, 20.0]);
        pw.subrole = "AXSecureTextField".into();
        pw.value = Some("hunter2".into());
        pw.children
            .push(el("AXStaticText", "inner", 10, [102.0, 142.0, 10.0, 10.0]));
        let mut field = el("AXTextField", "", 10, [100.0, 110.0, 100.0, 20.0]);
        field.placeholder = "User".into();
        field.value = Some("x".repeat(500));
        field.children.push(el(
            "AXButton",
            "inside a field",
            10,
            [105.0, 112.0, 10.0, 10.0],
        ));
        let mut window = el("AXWindow", "Sign in", 10, [100.0, 100.0, 400.0, 300.0]);
        window.children = vec![
            field,
            pw,
            el("AXButton", "OK", 10, [100.0, 180.0, 50.0, 20.0]),
            el("AXButton", "Injected", 11, [100.0, 220.0, 50.0, 20.0]),
            el("AXButton", "", 10, [300.0, 220.0, 50.0, 20.0]),
            el("AXRadioButton", "General", 10, [200.0, 100.0, 50.0, 20.0]),
        ];
        window.children[5].subrole = "AXTabButton".into();
        let owner = |pid: i32| {
            Some(TargetBinding {
                pid: pid as u32,
                start_time: if pid == 10 { 99 } else { 1 },
            })
        };
        let node = to_ax(&window, &m, &owner);
        assert!(
            node.children[1].secure
                && node.children[1].value.is_none()
                && node.children[1].children.is_empty()
        );
        assert!(
            node.children[0].children.is_empty(),
            "never walked below a text field"
        );
        assert_eq!(
            node.children[0].value.as_ref().unwrap().len(),
            MAX_VALUE_CHARS
        );
        let (table, _) = element_table(&[node], APP, [400, 300]);
        let names: Vec<_> = table
            .iter()
            .map(|e| {
                (
                    e.role.as_str(),
                    e.title.clone().or(e.placeholder.clone()).unwrap(),
                    e.x,
                    e.y,
                )
            })
            .collect();
        assert_eq!(
            names,
            vec![
                ("tab", "General".into(), 100, 0),
                ("field", "User".into(), 0, 10),
                ("button", "OK".to_string(), 0, 80),
            ]
        );
        assert_eq!(role("AXSecureTextField", ""), "field");
        assert_eq!(role("AXSomethingNew", ""), "group");
        assert!(
            is_secure("AXTextField", "AXSecureTextField") && is_secure("AXSecureTextField", "")
        );
        assert!(!is_secure("AXTextField", ""));
    }

    #[test]
    fn retina_frames_map_to_frame_pixels() {
        let area = DisplayGeometry {
            id: 1,
            x: 1044.0,
            y: 662.0,
            width_pt: 436.0,
            height_pt: 288.0,
            scale: 2.0,
        };
        let m = ShotMapping::new(872, 576, area);
        let n = to_ax(
            &el("AXButton", "Search", 10, [1052.0, 670.0, 60.0, 24.0]),
            &m,
            &|_| Some(APP),
        );
        assert_eq!(n.rect, [16, 16, 120, 48]);
        let tiny = to_ax(
            &el("AXButton", "dot", 10, [1052.0, 670.0, 1.0, 1.0]),
            &m,
            &|_| Some(APP),
        );
        assert_eq!(element_table(&[tiny], APP, [872, 576]).0.len(), 0);
    }

    fn snap(role: &str, name: &str, f: [f64; 4], pid: i32) -> ElementSnapshot {
        ElementSnapshot {
            role: role.into(),
            name: name.into(),
            frame: f,
            enabled: true,
            pid,
        }
    }

    #[test]
    fn stale_check_compares_role_name_and_frame() {
        let then = snap("AXButton", "Send", [10.0, 20.0, 60.0, 24.0], 42);
        assert_eq!(changed(&then, Some(&then.clone())), None);
        assert_eq!(
            changed(
                &then,
                Some(&snap("AXButton", "Send", [10.6, 20.0, 60.0, 24.4], 42))
            ),
            None
        );
        let mut disabled = then.clone();
        disabled.enabled = false;
        assert_eq!(changed(&then, Some(&disabled)), None, "reported separately");
        assert_eq!(changed(&then, None), Some("element gone"));
        assert_eq!(
            changed(&then, Some(&snap("AXStaticText", "Send", then.frame, 42))),
            Some("role changed")
        );
        assert_eq!(
            changed(&then, Some(&snap("AXButton", "Delete", then.frame, 42))),
            Some("label changed")
        );
        assert_eq!(
            changed(
                &then,
                Some(&snap("AXButton", "Send", [10.0, 60.0, 60.0, 24.0], 42))
            ),
            Some("frame changed")
        );
        assert_eq!(
            changed(&then, Some(&snap("AXButton", "Send", then.frame, 7))),
            Some("element in another process")
        );
        let raw = el("AXButton", "Send", 42, [10.0, 20.0, 60.0, 24.0]);
        assert_eq!(ElementSnapshot::of(&raw).unwrap().center(), (40.0, 32.0));
        assert_eq!(ElementSnapshot::of(&AxRaw { frame: None, ..raw }), None);
    }
}
