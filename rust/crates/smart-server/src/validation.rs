//! Small zod-compatible validators for the auth/CLI endpoints.
//! Mirrors z.string().trim().min().max(), z.enum(), z.array(), z.object()
//! default error messages and `.flatten()` output shape.

use crate::util::js_len;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const CLI_SCOPES: [&str; 4] = ["read", "ops:write", "web:deploy", "auth:admin"];
const CLI_SCOPES_EXPECTED: &str = "'read' | 'ops:write' | 'web:deploy' | 'auth:admin'";

#[derive(Debug, Default)]
pub struct ZodErrors {
    pub form: Vec<String>,
    pub fields: Vec<(String, Vec<String>)>,
}

impl ZodErrors {
    pub fn add_form(&mut self, msg: impl Into<String>) {
        self.form.push(msg.into());
    }

    pub fn add_field(&mut self, field: &str, msg: impl Into<String>) {
        let msg = msg.into();
        if let Some((_, msgs)) = self.fields.iter_mut().find(|(f, _)| f == field) {
            msgs.push(msg);
        } else {
            self.fields.push((field.to_string(), vec![msg]));
        }
    }

    pub fn ok(&self) -> bool {
        self.form.is_empty() && self.fields.is_empty()
    }

    pub fn first_message(&self) -> Option<String> {
        if let Some(m) = self.form.first() {
            return Some(m.clone());
        }
        self.fields
            .first()
            .and_then(|(_, msgs)| msgs.first().cloned())
    }

    /// zod `error.flatten()` shape: `{ formErrors: [], fieldErrors: { ... } }`.
    pub fn flatten(&self) -> Value {
        let mut fields = Map::new();
        // preserve insertion order as serde_json uses preserve_order
        for (k, msgs) in &self.fields {
            fields.insert(
                k.clone(),
                Value::Array(msgs.iter().map(|m| Value::String(m.clone())).collect()),
            );
        }
        serde_json::json!({
            "formErrors": self.form,
            "fieldErrors": Value::Object(fields),
        })
    }
}

/// JS typeof-style zod received type names.
pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

pub fn parse_object<'a>(
    v: &'a Value,
    errs: &mut ZodErrors,
) -> Option<&'a Map<String, Value>> {
    match v {
        Value::Object(m) => Some(m),
        _ => {
            errs.add_form(format!("Expected object, received {}", type_name(v)));
            None
        }
    }
}

/// Validate a string field with zod ordering: trim -> min -> max.
/// `min`/`max` are `(limit, optional_custom_message)`.
pub fn check_string(
    v: &Value,
    trim: bool,
    min: Option<(usize, Option<&str>)>,
    max: Option<(usize, Option<&str>)>,
) -> Result<String, String> {
    let Value::String(raw) = v else {
        return Err(format!("Expected string, received {}", type_name(v)));
    };
    let mut s = raw.clone();
    if trim {
        s = s.trim().to_string();
    }
    let len = js_len(&s);
    if let Some((n, custom)) = min {
        if len < n {
            return Err(custom
                .map(|m| m.to_string())
                .unwrap_or_else(|| format!("String must contain at least {n} character(s)")));
        }
    }
    if let Some((n, custom)) = max {
        if len > n {
            return Err(custom
                .map(|m| m.to_string())
                .unwrap_or_else(|| format!("String must contain at most {n} character(s)")));
        }
    }
    Ok(s)
}

/// Required/optional string field helper. Missing = undefined.
pub fn string_field(
    obj: &Map<String, Value>,
    field: &str,
    required: bool,
    trim: bool,
    min: Option<(usize, Option<&str>)>,
    max: Option<(usize, Option<&str>)>,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => {
            if required {
                errs.add_field(field, "Required");
            }
            None
        }
        Some(v) => match check_string(v, trim, min, max) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

/// z.array(z.enum(CLI_SCOPES))
pub fn enum_array_field(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<Vec<String>> {
    let Some(v) = obj.get(field) else {
        return None;
    };
    let Value::Array(items) = v else {
        errs.add_field(field, format!("Expected array, received {}", type_name(v)));
        return None;
    };
    let mut out = Vec::new();
    let mut bad = false;
    for item in items {
        match item {
            Value::String(s) => {
                if CLI_SCOPES.contains(&s.as_str()) {
                    out.push(s.clone());
                } else {
                    bad = true;
                    errs.add_field(
                        field,
                        format!(
                            "Invalid enum value. Expected {CLI_SCOPES_EXPECTED}, received '{s}'"
                        ),
                    );
                }
            }
            other => {
                bad = true;
                errs.add_field(
                    field,
                    format!(
                        "Expected {CLI_SCOPES_EXPECTED}, received {}",
                        type_name(other)
                    ),
                );
            }
        }
    }
    if bad {
        None
    } else {
        Some(out)
    }
}

/// Used only to keep deterministic key ordering when comparing flattened errors.
#[allow(dead_code)]
pub fn ordered_field_map(pairs: Vec<(String, Vec<String>)>) -> BTreeMap<String, Vec<String>> {
    pairs.into_iter().collect()
}
