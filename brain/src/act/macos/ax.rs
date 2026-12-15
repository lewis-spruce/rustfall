//! AX reads at a global point. Fails soft: no permission or no element gives
//! an empty chain. A secure text field's value is never requested.

use std::ffi::c_void;

use super::ffi::*;
use crate::act::ax::{AxElement, is_secure};

fn attr(elem: AXUIElementRef, name: &str) -> Option<CFTypeRef> {
    let key = CfString::new(name);
    let mut value: CFTypeRef = std::ptr::null();
    // SAFETY: elem is a live AXUIElement; value is an out pointer we own.
    let err = unsafe { AXUIElementCopyAttributeValue(elem, key.0, &mut value) };
    if err == 0 && !value.is_null() { Some(value) } else { None }
}

/// String, number or bool attribute as text (owned value released here).
fn attr_text(elem: AXUIElementRef, name: &str) -> String {
    let Some(v) = attr(elem, name) else { return String::new() };
    // SAFETY: v is a retained CFTypeRef from AXUIElementCopyAttributeValue.
    unsafe {
        let tid = CFGetTypeID(v);
        let out = if tid == CFStringGetTypeID() {
            cfstring_to_string(v)
        } else if tid == CFNumberGetTypeID() {
            let mut d = 0f64;
            // kCFNumberDoubleType = 13
            if CFNumberGetValue(v, 13, &mut d as *mut f64 as *mut c_void) != 0 {
                if d.fract() == 0.0 { format!("{}", d as i64) } else { d.to_string() }
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        CFRelease(v);
        out
    }
}

fn describe(elem: AXUIElementRef) -> AxElement {
    let mut out = AxElement {
        role: attr_text(elem, "AXRole"),
        subrole: attr_text(elem, "AXSubrole"),
        title: attr_text(elem, "AXTitle"),
        description: attr_text(elem, "AXDescription"),
        ..Default::default()
    };
    if !is_secure(&out.role, &out.subrole) {
        out.value = attr_text(elem, "AXValue");
    }
    if let Some(pos) = attr(elem, "AXPosition") {
        let mut p = CGPoint::default();
        // SAFETY: pos is an AXValue; we pass a CGPoint-sized buffer.
        unsafe {
            if AXValueGetValue(pos, kAXValueCGPointType, &mut p as *mut CGPoint as *mut c_void) != 0 {
                out.x = p.x;
                out.y = p.y;
            }
            CFRelease(pos);
        }
    }
    if let Some(size) = attr(elem, "AXSize") {
        let mut s = CGSize::default();
        // SAFETY: as above, a CGSize-sized buffer.
        unsafe {
            if AXValueGetValue(size, kAXValueCGSizeType, &mut s as *mut CGSize as *mut c_void) != 0 {
                out.w = s.width;
                out.h = s.height;
            }
            CFRelease(size);
        }
    }
    out
}

/// The element at a global point plus up to `depth` ancestors.
pub fn element_chain(gx: f64, gy: f64, depth: usize) -> Vec<AxElement> {
    // SAFETY: AX calls on owned references, each released once.
    unsafe {
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return Vec::new();
        }
        let mut elem: AXUIElementRef = std::ptr::null();
        let err = AXUIElementCopyElementAtPosition(system, gx as f32, gy as f32, &mut elem);
        CFRelease(system);
        if err != 0 || elem.is_null() {
            return Vec::new();
        }
        let mut chain = vec![describe(elem)];
        let mut cur = elem;
        for _ in 0..depth {
            let parent = attr(cur, "AXParent");
            CFRelease(cur);
            let Some(p) = parent else {
                cur = std::ptr::null();
                break;
            };
            cur = p;
            let d = describe(cur);
            if d.role == "AXApplication" {
                break;
            }
            chain.push(d);
        }
        if !cur.is_null() {
            CFRelease(cur);
        }
        chain
    }
}

pub fn is_trusted() -> bool {
    // SAFETY: no arguments.
    unsafe { AXIsProcessTrusted() != 0 }
}
