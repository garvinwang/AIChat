//! Small helpers that mimic JavaScript value semantics, used by the ports of
//! existing TypeScript helpers so their JSON output matches byte-for-byte.

use serde_json::Value;

pub fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) => true,
        Some(Value::Object(_)) => true,
    }
}

pub fn js_truthy_str(s: &str) -> bool {
    !s.is_empty()
}

/// JS `String(v)` conversion (best-effort for JSON values).
pub fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                js_number_to_string(f)
            } else {
                n.to_string()
            }
        }
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|x| {
                if matches!(x, Value::Null) {
                    String::new()
                } else {
                    js_string(Some(x))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

/// JS `String(number)` for typical values (integers without `.0`).
pub fn js_number_to_string(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_string();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if f == f.trunc() && f.abs() < 1e21 {
        if f == 0.0 {
            return "0".to_string();
        }
        return format!("{}", f as i64);
    }
    let s = format!("{f}");
    s
}

/// JS `String(x) || fallback` – returns the supplied fallback when `x` is falsy.
pub fn js_or(v: Option<&Value>, fallback: &str) -> String {
    if js_truthy(v) {
        js_string(v)
    } else {
        fallback.to_string()
    }
}

/// JS `String.prototype.slice(0, n)` (counts UTF-16 code units).
pub fn js_slice(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for ch in s.chars() {
        let units = ch.len_utf16();
        if count + units > n {
            break;
        }
        count += units;
        out.push(ch);
    }
    out
}

/// JS `Number(x)`: null -> 0, booleans -> 0/1, strings parsed, absent/invalid -> NaN.
pub fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Some(Value::Array(_)) | Some(Value::Object(_)) => f64::NAN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slices_by_utf16_units() {
        assert_eq!(js_slice("示例站点 · 企业官网", 6), "示例站点 ·");
        assert_eq!(js_slice("abcdef", 3), "abc");
    }

    #[test]
    fn number_to_string() {
        assert_eq!(js_number_to_string(72.0), "72");
        assert_eq!(js_number_to_string(0.5), "0.5");
    }

    #[test]
    fn truthy_matches_js() {
        assert!(!js_truthy(Some(&json!(null))));
        assert!(!js_truthy(Some(&json!(""))));
        assert!(!js_truthy(Some(&json!(0))));
        assert!(js_truthy(Some(&json!([]))));
        assert!(js_truthy(Some(&json!({}))));
    }
}

/// JS string `.length` (UTF-16 code units).
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `Number` JSON representation (integral values as integers).
pub fn js_num_value(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
        serde_json::json!(f as i64)
    } else {
        serde_json::json!(f)
    }
}

/// JS `encodeURIComponent`.
pub fn js_encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || "-_.!~*'()".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// JS `String(v ?? '')`.
pub fn js_nil_to_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(x) => js_string(Some(x)),
    }
}
