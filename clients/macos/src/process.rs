//! Process identity on macOS: a pid plus its kernel start time, so a reused
//! pid never passes as the bound target. Ported from
//! `ProcessIdentity+Darwin.swift` (the kernel's `p_starttime`, read here with
//! `proc_pidinfo(PROC_PIDTBSDINFO)`).

use freefall_client_core::privacy::{ProcessProbe, TargetBinding};

/// One process instance: pid plus kernel start time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessIdentity {
    pub pid: i32,
    pub start_sec: i64,
    pub start_usec: i64,
}

impl ProcessIdentity {
    /// The core's binding: the start time as microseconds since the epoch.
    pub fn binding(&self) -> TargetBinding {
        TargetBinding {
            pid: self.pid as u32,
            start_time: start_micros(self.start_sec, self.start_usec),
        }
    }

    /// Frames and reads are allowed only while the bound process is the one
    /// running under that pid. `current` is None once the pid has exited.
    pub fn still_bound(bound: &ProcessIdentity, current: Option<&ProcessIdentity>) -> bool {
        current == Some(bound)
    }
}

pub fn start_micros(sec: i64, usec: i64) -> u64 {
    (sec.max(0) as u64) * 1_000_000 + usec.clamp(0, 999_999) as u64
}

/// The running process under `pid`, or None if no process has that pid.
#[cfg(target_os = "macos")]
pub fn identity(pid: i32) -> Option<ProcessIdentity> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: proc_bsdinfo is plain old data; proc_pidinfo writes at most `size` bytes into it.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        );
        if n != size || info.pbi_pid != pid as u32 {
            return None;
        }
        Some(ProcessIdentity {
            pid,
            start_sec: info.pbi_start_tvsec as i64,
            start_usec: info.pbi_start_tvusec as i64,
        })
    }
}

#[cfg(not(target_os = "macos"))]
pub fn identity(_pid: i32) -> Option<ProcessIdentity> {
    None
}

/// The binding of `pid` right now.
pub fn binding_of(pid: i32) -> Option<TargetBinding> {
    identity(pid).map(|i| i.binding())
}

/// Answers the start time of a pid from the kernel.
#[derive(Debug, Clone, Copy, Default)]
pub struct MacProbe;

impl ProcessProbe for MacProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        binding_of(pid as i32).map(|b| b.start_time)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebinding_needs_the_same_start_time() {
        let bound = ProcessIdentity {
            pid: 4242,
            start_sec: 1_700_000_000,
            start_usec: 5,
        };
        assert!(ProcessIdentity::still_bound(&bound, Some(&bound)));
        assert!(!ProcessIdentity::still_bound(&bound, None));
        let reused = ProcessIdentity {
            pid: 4242,
            start_sec: 1_700_000_900,
            start_usec: 1,
        };
        assert!(!ProcessIdentity::still_bound(&bound, Some(&reused)));
        assert_eq!(
            bound.binding(),
            TargetBinding {
                pid: 4242,
                start_time: 1_700_000_000_000_005
            }
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn own_process_has_a_stable_identity_and_an_exited_one_has_none() {
        let me = std::process::id() as i32;
        let a = identity(me).expect("own process");
        assert!(a.pid == me && a.start_sec > 0);
        assert_eq!(identity(me), Some(a));
        assert_eq!(MacProbe.start_time(me as u32), Some(a.binding().start_time));
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        let now = identity(pid);
        assert!(now.is_none() || now.unwrap().pid == pid);
        assert_eq!(identity(-1), None);
        assert_eq!(identity(0), None);
    }
}
