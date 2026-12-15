//! The macOS privacy permissions Freefall needs, checked without prompting.
//! Ported from `freefall-client doctor`, `PermissionAdvance.swift` and the
//! status half of `MicrophonePermission` (Audio.swift).
//!
//! [`status`] only preflights (`CGPreflight*`, `AXIsProcessTrusted`,
//! `authorizationStatus`): it never shows a system prompt. The `request_*`
//! functions do prompt and are for the app's onboarding only.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    ScreenRecording,
    Accessibility,
    PostEvents,
    ListenEvents,
    Microphone,
}

impl Permission {
    pub const ALL: [Permission; 5] = [
        Permission::ScreenRecording,
        Permission::Accessibility,
        Permission::PostEvents,
        Permission::ListenEvents,
        Permission::Microphone,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Permission::ScreenRecording => "Screen Recording",
            Permission::Accessibility => "Accessibility",
            Permission::PostEvents => "Post events",
            Permission::ListenEvents => "Listen to input",
            Permission::Microphone => "Microphone",
        }
    }

    /// Why Freefall needs it, in plain words.
    pub fn note(self) -> &'static str {
        match self {
            Permission::ScreenRecording => "to see the screen or the app you share",
            Permission::Accessibility => "to read and press buttons in the app it works in",
            Permission::PostEvents => "to click and type for you",
            Permission::ListenEvents => "needed to stop when you touch the mouse or keyboard",
            Permission::Microphone => "for push to talk and Live",
        }
    }

    /// The System Settings pane for it.
    pub fn settings_url(self) -> &'static str {
        match self {
            Permission::ScreenRecording => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            Permission::Accessibility | Permission::PostEvents => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            Permission::ListenEvents => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
            }
            Permission::Microphone => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
            }
        }
    }
}

/// `AVAuthorizationStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicStatus {
    NotDetermined,
    Restricted,
    Denied,
    Authorized,
}

impl MicStatus {
    pub fn from_raw(v: isize) -> MicStatus {
        match v {
            3 => MicStatus::Authorized,
            2 => MicStatus::Denied,
            1 => MicStatus::Restricted,
            _ => MicStatus::NotDetermined,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionStatus {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub post_events: bool,
    pub listen_events: bool,
    pub microphone: MicStatus,
}

impl PermissionStatus {
    pub fn granted(&self, p: Permission) -> bool {
        match p {
            Permission::ScreenRecording => self.screen_recording,
            Permission::Accessibility => self.accessibility,
            Permission::PostEvents => self.post_events,
            Permission::ListenEvents => self.listen_events,
            Permission::Microphone => self.microphone == MicStatus::Authorized,
        }
    }
    pub fn missing(&self) -> Vec<Permission> {
        Permission::ALL
            .into_iter()
            .filter(|p| !self.granted(*p))
            .collect()
    }
    /// The `doctor` lines: `ok  Screen Recording` / `MISS Accessibility  (...)`.
    pub fn report(&self) -> Vec<String> {
        Permission::ALL
            .into_iter()
            .map(|p| {
                let note = match p {
                    Permission::ListenEvents => p.note().to_string(),
                    Permission::Microphone if self.microphone == MicStatus::NotDetermined => {
                        "not asked yet".into()
                    }
                    _ => String::new(),
                };
                let mark = if self.granted(p) { "ok  " } else { "MISS" };
                if note.is_empty() {
                    format!("{mark} {}", p.title())
                } else {
                    format!("{mark} {}  ({note})", p.title())
                }
            })
            .collect()
    }
}

/// A delayed onboarding step belongs to the page that scheduled it: it
/// advances only if the delay finished and that page is still current.
pub fn advance_after_delay<P: PartialEq>(
    page: &P,
    delay: impl FnOnce() -> Result<(), ()>,
    current: impl FnOnce() -> Option<P>,
) -> bool {
    if delay().is_err() {
        return false;
    }
    current().as_ref() == Some(page)
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use objc2_application_services::AXIsProcessTrusted;
    use objc2_av_foundation::{AVCaptureDevice, AVMediaTypeAudio};
    use objc2_core_graphics::{
        CGPreflightListenEventAccess, CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess,
        CGRequestListenEventAccess, CGRequestPostEventAccess, CGRequestScreenCaptureAccess,
    };

    pub fn microphone() -> MicStatus {
        // SAFETY: AVMediaTypeAudio is a framework constant; the call only reads the status.
        unsafe {
            match AVMediaTypeAudio {
                Some(t) => {
                    MicStatus::from_raw(AVCaptureDevice::authorizationStatusForMediaType(t).0)
                }
                None => MicStatus::NotDetermined,
            }
        }
    }

    /// Every permission, preflight only: never prompts.
    pub fn status() -> PermissionStatus {
        PermissionStatus {
            screen_recording: CGPreflightScreenCaptureAccess(),
            // SAFETY: no arguments; reads this process's trust state.
            accessibility: unsafe { AXIsProcessTrusted() },
            post_events: CGPreflightPostEventAccess(),
            listen_events: CGPreflightListenEventAccess(),
            microphone: microphone(),
        }
    }

    /// Onboarding only: shows the system prompt (or the Settings pane).
    pub fn request(p: Permission) -> bool {
        match p {
            Permission::ScreenRecording => CGRequestScreenCaptureAccess(),
            Permission::PostEvents | Permission::Accessibility => CGRequestPostEventAccess(),
            Permission::ListenEvents => CGRequestListenEventAccess(),
            Permission::Microphone => false, // AVCaptureDevice.requestAccess needs the app's run loop; the GUI owns it.
        }
    }
}

#[cfg(target_os = "macos")]
pub use mac::{microphone, request, status};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_permission_advance_does_not_skip_another_page() {
        let page = std::cell::Cell::new(Some(0));
        assert!(!advance_after_delay(
            &0,
            || {
                page.set(Some(1));
                Ok(())
            },
            || page.get()
        ));
        let revoked = std::cell::Cell::new(Some(0));
        assert!(!advance_after_delay(
            &0,
            || {
                revoked.set(None);
                Ok(())
            },
            || revoked.get()
        ));
        assert!(advance_after_delay(&0, || Ok(()), || Some(0)));
        assert!(!advance_after_delay(&0, || Err(()), || Some(0)));
    }

    #[test]
    fn report_marks_what_is_missing() {
        let s = PermissionStatus {
            screen_recording: true,
            accessibility: false,
            post_events: false,
            listen_events: false,
            microphone: MicStatus::NotDetermined,
        };
        assert_eq!(
            s.missing(),
            [
                Permission::Accessibility,
                Permission::PostEvents,
                Permission::ListenEvents,
                Permission::Microphone
            ]
        );
        let r = s.report();
        assert_eq!(r[0], "ok   Screen Recording");
        assert_eq!(r[1], "MISS Accessibility");
        assert!(r[3].contains("touch the mouse"));
        assert_eq!(r[4], "MISS Microphone  (not asked yet)");
        assert_eq!(MicStatus::from_raw(3), MicStatus::Authorized);
    }

    /// On this machine: whatever is granted, the check never prompts and
    /// reports a consistent answer twice in a row.
    #[cfg(target_os = "macos")]
    #[test]
    fn status_is_a_stable_preflight() {
        let a = status();
        assert_eq!(a, status());
        eprintln!("{}", a.report().join("\n"));
    }
}
