//! Pointer lane from config:
//!
//! ```text
//! pointer = ""                          off (default)
//! pointer = "dexter"                    dexter-server at RUSTFALL_DEXTER_URL
//! pointer = "dexter:ws://host:8765/ws"  dexter-server at that URL
//! ```

use std::sync::Arc;

use super::Pointer;
use super::dexter::{DexterPointer, Guard, check_url, cleartext_remote, pointer_error};
use crate::config::{Config, split_spec};
use crate::error::Result;
use crate::pyfmt::py_repr;

pub fn pointer_url(spec: &str, cfg: &Config) -> Result<String> {
    let (vendor, rest) = split_spec(spec);
    if vendor != "dexter" {
        return Err(pointer_error(format!("unknown pointer {} (use dexter or dexter:ws://host:port/ws)", py_repr(spec))));
    }
    let url = if rest.is_empty() { cfg.dexter_url.clone() } else { rest };
    if url.is_empty() {
        return Err(pointer_error("pointer dexter needs RUSTFALL_DEXTER_URL (for example ws://127.0.0.1:8770/ws)"));
    }
    check_url(&url)?;
    if cleartext_remote(&url) && !cfg.dexter_allow_cleartext {
        return Err(pointer_error(format!(
            "{url} would send app frames to another host unencrypted. Use wss:// or an SSH tunnel to a 127.0.0.1 port, \
             or set RUSTFALL_DEXTER_ALLOW_CLEARTEXT=1 on a network you trust"
        )));
    }
    Ok(url)
}

/// privacy::check against cfg.pointer_guard_box, or None when unset.
pub fn guard_for(cfg: &Config) -> Result<Option<Guard>> {
    if cfg.pointer_guard_box.is_empty() {
        return Ok(None);
    }
    let vals: Vec<i64> = cfg
        .pointer_guard_box
        .split(',')
        .map(|v| v.trim().parse::<i64>())
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| pointer_error("pointer_guard_box must be x0,y0,x1,y1"))?;
    let [x0, y0, x1, y1] = vals[..] else {
        return Err(pointer_error("pointer_guard_box must be x0,y0,x1,y1"));
    };
    Ok(Some(Arc::new(move |jpeg: &[u8]| crate::privacy::check(jpeg, (x0, y0, x1, y1), crate::privacy::MAX_LIT_OUTSIDE))))
}

/// The configured pointer lane, or None when it is off.
pub fn get_pointer(spec: &str, cfg: &Config) -> Result<Option<Arc<dyn Pointer>>> {
    let s = spec.trim().to_lowercase();
    if s.is_empty() || s == "off" || s == "none" {
        return Ok(None);
    }
    let mut p = DexterPointer::new(&pointer_url(spec, cfg)?)?;
    p.key = cfg.api_key("dexter");
    p.max_seconds = cfg.pointer_max_seconds;
    p.max_presses = cfg.pointer_max_presses;
    p.guard = guard_for(cfg)?;
    p.package_version = format!("rustfall-{}", crate::VERSION);
    Ok(Some(Arc::new(p)))
}
