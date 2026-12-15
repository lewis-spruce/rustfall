//! The subset of JSON Schema (2020-12) the protocol file uses: $ref, type,
//! enum, const, required, properties, additionalProperties, items, min/max
//! items, length and value bounds, allOf, anyOf, oneOf, if/then/else.

use std::sync::LazyLock;

use serde_json::Value;

pub static SPEC: LazyLock<Value> = LazyLock::new(|| {
    // Relative to this file, so other crates can include it with #[path].
    serde_json::from_str(include_str!("../../../protocol/rustfall-protocol.v1.json")).unwrap()
});

fn resolve<'a>(root: &'a Value, r: &str) -> &'a Value {
    let mut node = root;
    for part in r.trim_start_matches("#/").split('/') {
        node = &node[part];
    }
    node
}

fn type_ok(t: &str, v: &Value) -> bool {
    match t {
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "null" => v.is_null(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|f| f.fract() == 0.0),
        _ => false,
    }
}

/// Errors for `v` against `schema` (empty = valid).
pub fn errors(schema: &Value, v: &Value, at: &str) -> Vec<String> {
    let root = &*SPEC;
    let mut out = Vec::new();
    let Some(s) = schema.as_object() else { return out };
    if let Some(Value::String(r)) = s.get("$ref") {
        out.extend(errors(resolve(root, r), v, at));
    }
    match s.get("type") {
        Some(Value::String(t)) if !type_ok(t, v) => out.push(format!("{at}: not {t}: {v}")),
        Some(Value::Array(ts)) if !ts.iter().any(|t| t.as_str().is_some_and(|t| type_ok(t, v))) => {
            out.push(format!("{at}: not any of {ts:?}: {v}"))
        }
        _ => {}
    }
    if let Some(Value::Array(e)) = s.get("enum") {
        if !e.contains(v) {
            out.push(format!("{at}: {v} not in enum"));
        }
    }
    if let Some(c) = s.get("const") {
        if c != v {
            out.push(format!("{at}: {v} != const {c}"));
        }
    }
    if let Some(o) = v.as_object() {
        if let Some(Value::Array(req)) = s.get("required") {
            for k in req.iter().filter_map(Value::as_str) {
                if !o.contains_key(k) {
                    out.push(format!("{at}: missing {k}"));
                }
            }
        }
        let props = s.get("properties").and_then(Value::as_object);
        for (k, val) in o {
            match props.and_then(|p| p.get(k)) {
                Some(p) => out.extend(errors(p, val, &format!("{at}.{k}"))),
                None => match s.get("additionalProperties") {
                    Some(Value::Bool(false)) => out.push(format!("{at}: unknown field {k}")),
                    Some(extra @ Value::Object(_)) => out.extend(errors(extra, val, &format!("{at}.{k}"))),
                    _ => {}
                },
            }
        }
    }
    if let Some(a) = v.as_array() {
        if let Some(items) = s.get("items") {
            for (i, x) in a.iter().enumerate() {
                out.extend(errors(items, x, &format!("{at}[{i}]")));
            }
        }
        if s.get("minItems").and_then(Value::as_u64).is_some_and(|n| (a.len() as u64) < n) {
            out.push(format!("{at}: too few items"));
        }
        if s.get("maxItems").and_then(Value::as_u64).is_some_and(|n| (a.len() as u64) > n) {
            out.push(format!("{at}: too many items"));
        }
    }
    if let Some(t) = v.as_str() {
        let n = t.chars().count() as u64;
        if s.get("minLength").and_then(Value::as_u64).is_some_and(|m| n < m)
            || s.get("maxLength").and_then(Value::as_u64).is_some_and(|m| n > m)
        {
            out.push(format!("{at}: bad length"));
        }
    }
    if let Some(x) = v.as_f64() {
        let num = |k: &str| s.get(k).and_then(Value::as_f64);
        if num("minimum").is_some_and(|m| x < m)
            || num("maximum").is_some_and(|m| x > m)
            || num("exclusiveMinimum").is_some_and(|m| x <= m)
        {
            out.push(format!("{at}: {x} out of range"));
        }
    }
    if let Some(Value::Array(all)) = s.get("allOf") {
        for sub in all {
            out.extend(errors(sub, v, at));
        }
    }
    if let Some(Value::Array(any)) = s.get("anyOf") {
        if !any.iter().any(|sub| errors(sub, v, at).is_empty()) {
            out.push(format!("{at}: matches no anyOf"));
        }
    }
    if let Some(Value::Array(one)) = s.get("oneOf") {
        let n = one.iter().filter(|sub| errors(sub, v, at).is_empty()).count();
        if n != 1 {
            out.push(format!("{at}: matches {n} of oneOf"));
        }
    }
    if let Some(cond) = s.get("if") {
        let branch = if errors(cond, v, at).is_empty() { s.get("then") } else { s.get("else") };
        if let Some(b) = branch {
            out.extend(errors(b, v, at));
        }
    }
    out
}

/// Panic unless `event` is a valid envelope.
pub fn assert_valid(event: &Value) {
    let errs = errors(&SPEC["$defs"]["Envelope"], event, "$");
    assert!(errs.is_empty(), "frame outside the spec: {event}\n{}", errs.join("\n"));
}
