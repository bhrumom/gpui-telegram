//! Zero-token template, JSON path, and deterministic predicate evaluator.
//!
//! Supports:
//! - `{{ $trigger.foo.bar }}`
//! - `{{ $steps.node_id.items[0].title }}`
//! - `{{ $locals.key }}` (intra-node micro-op outputs)
//! - `{{ $kv.cursor }}`
//! - `{{ $item.url }}` (inside `ForEach`)
//! - `{{ $secrets.api_key }}` (vault-backed; tracked for automatic redaction in persisted logs)

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::workflows::model::PredicateExpr;

/// Read-only evaluation context passed into expression resolution.
pub struct EvalContext<'a> {
    pub trigger: &'a Value,
    pub steps: &'a BTreeMap<String, Value>,
    pub locals: &'a BTreeMap<String, Value>,
    pub kv: &'a BTreeMap<String, Value>,
    pub item: Option<&'a Value>,
    pub secret_resolver: &'a dyn Fn(&str) -> Option<String>,
}

/// Result of resolving a JSON template value, tracking any vault secrets interpolated
/// so callers can redact them before persisting outputs or logs.
#[derive(Debug, Clone)]
pub struct ResolvedValue {
    pub value: Value,
    pub resolved_secrets: Vec<String>,
}

/// Resolves all `{{ ... }}` placeholders inside an arbitrary JSON [`Value`].
///
/// If a string consists solely of a single `{{ expr }}` token, its exact JSON type
/// (Array, Object, Number, Bool, Null) is preserved instead of stringifying.
pub fn resolve_value(input: &Value, ctx: &EvalContext<'_>) -> ResolvedValue {
    let mut secrets = Vec::new();
    let value = resolve_inner(input, ctx, &mut secrets);
    ResolvedValue {
        value,
        resolved_secrets: secrets,
    }
}

/// Resolves a string template to a `String`.
pub fn resolve_template(template: &str, ctx: &EvalContext<'_>) -> (String, Vec<String>) {
    let mut secrets = Vec::new();
    let out = render_template_string(template, ctx, &mut secrets);
    (out, secrets)
}

/// Extracts a nested value using dotted/indexed path syntax (e.g. `$steps.fetch.items[0].id`).
pub fn extract_path(path: &str, ctx: &EvalContext<'_>, secrets: &mut Vec<String>) -> Option<Value> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(secret_key) = trimmed.strip_prefix("$secrets.") {
        let key = secret_key.trim();
        let secret = (ctx.secret_resolver)(key)?;
        if !secret.is_empty() {
            secrets.push(secret.clone());
        }
        return Some(Value::String(secret));
    }

    let (root_val, remainder) = if trimmed == "$trigger" {
        return Some(ctx.trigger.clone());
    } else if let Some(rest) = trimmed.strip_prefix("$trigger.") {
        (ctx.trigger, rest)
    } else if trimmed == "$item" {
        return ctx.item.cloned();
    } else if let Some(rest) = trimmed.strip_prefix("$item.") {
        (ctx.item?, rest)
    } else if let Some(rest) = trimmed.strip_prefix("$steps.") {
        let (key, tail) = split_head_segment(rest);
        let root = ctx.steps.get(key)?;
        if tail.is_empty() {
            return Some(root.clone());
        }
        (root, tail)
    } else if let Some(rest) = trimmed.strip_prefix("$locals.") {
        let (key, tail) = split_head_segment(rest);
        let root = ctx.locals.get(key)?;
        if tail.is_empty() {
            return Some(root.clone());
        }
        (root, tail)
    } else if let Some(rest) = trimmed.strip_prefix("$kv.") {
        let (key, tail) = split_head_segment(rest);
        let root = ctx.kv.get(key)?;
        if tail.is_empty() {
            return Some(root.clone());
        }
        (root, tail)
    } else {
        // Bare path checks locals -> steps -> trigger for ergonomic short references.
        let (key, tail) = split_head_segment(trimmed);
        let root = ctx
            .locals
            .get(key)
            .or_else(|| ctx.steps.get(key))
            .or_else(|| ctx.trigger.get(key))?;
        if tail.is_empty() {
            return Some(root.clone());
        }
        (root, tail)
    };

    navigate_json(root_val, remainder).cloned()
}

/// Evaluates a zero-token [`PredicateExpr`] against the current [`EvalContext`].
pub fn eval_predicate(pred: &PredicateExpr, ctx: &EvalContext<'_>) -> bool {
    match pred {
        PredicateExpr::Eq { left, right } => {
            resolve_value(left, ctx).value == resolve_value(right, ctx).value
        }
        PredicateExpr::Ne { left, right } => {
            resolve_value(left, ctx).value != resolve_value(right, ctx).value
        }
        PredicateExpr::Gt { left, right } => {
            match (
                as_f64(&resolve_value(left, ctx).value),
                as_f64(&resolve_value(right, ctx).value),
            ) {
                (Some(a), Some(b)) => a > b,
                _ => false,
            }
        }
        PredicateExpr::Lt { left, right } => {
            match (
                as_f64(&resolve_value(left, ctx).value),
                as_f64(&resolve_value(right, ctx).value),
            ) {
                (Some(a), Some(b)) => a < b,
                _ => false,
            }
        }
        PredicateExpr::Contains { haystack, needle } => {
            let h = resolve_value(haystack, ctx).value;
            let n = resolve_value(needle, ctx).value;
            match (h, n) {
                (Value::String(hs), Value::String(ns)) => hs.contains(&ns),
                (Value::Array(arr), target) => arr.contains(&target),
                (Value::Object(map), Value::String(key)) => map.contains_key(&key),
                _ => false,
            }
        }
        PredicateExpr::NonEmpty { value } => match resolve_value(value, ctx).value {
            Value::Null => false,
            Value::Bool(b) => b,
            Value::Number(_) => true,
            Value::String(s) => !s.trim().is_empty(),
            Value::Array(arr) => !arr.is_empty(),
            Value::Object(map) => !map.is_empty(),
        },
        PredicateExpr::Exists { path } => {
            let mut secrets = Vec::new();
            matches!(extract_path(path, ctx, &mut secrets), Some(v) if !v.is_null())
        }
        PredicateExpr::And { terms } => terms.iter().all(|t| eval_predicate(t, ctx)),
        PredicateExpr::Or { terms } => terms.iter().any(|t| eval_predicate(t, ctx)),
        PredicateExpr::Not { inner } => !eval_predicate(inner, ctx),
    }
}

/// Redacts any secret strings recursively from a JSON value before persistence or logging.
pub fn redact_secrets_in_value(value: &Value, secrets: &[String]) -> Value {
    if secrets.is_empty() {
        return value.clone();
    }
    match value {
        Value::String(s) => Value::String(redact_secrets_in_str(s, secrets)),
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| redact_secrets_in_value(v, secrets))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), redact_secrets_in_value(v, secrets));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn redact_secrets_in_str(input: &str, secrets: &[String]) -> String {
    let mut out = input.to_string();
    for secret in secrets {
        if !secret.is_empty() && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "[REDACTED_SECRET]");
        }
    }
    out
}

/// Navigates a JSON value by dotted/indexed path (e.g. `data.items[0].id`).
pub fn navigate_json<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(root);
    }
    let mut current = root;
    for raw_seg in path.split('.') {
        if raw_seg.is_empty() {
            continue;
        }
        // Support `items[0][1]` or `[0]`
        let mut rem = raw_seg;
        if let Some(bracket_pos) = rem.find('[') {
            let field = &rem[..bracket_pos];
            if !field.is_empty() {
                current = current.get(field)?;
            }
            rem = &rem[bracket_pos..];
            while let Some(after_open) = rem.strip_prefix('[') {
                let close_pos = after_open.find(']')?;
                let idx_str = &after_open[..close_pos];
                let idx: usize = idx_str.parse().ok()?;
                current = current.get(idx)?;
                rem = &after_open[close_pos + 1..];
            }
            if !rem.is_empty() {
                return None;
            }
        } else {
            current = current.get(rem)?;
        }
    }
    Some(current)
}

fn resolve_inner(input: &Value, ctx: &EvalContext<'_>, secrets: &mut Vec<String>) -> Value {
    match input {
        Value::String(s) => {
            let trimmed = s.trim();
            if let Some(inner) = trimmed
                .strip_prefix("{{")
                .and_then(|rest| rest.strip_suffix("}}"))
            {
                // Preserve exact JSON type when the whole string is one `{{ expr }}` without extra `{{`.
                if !inner.contains("{{") && !inner.contains("}}") {
                    return extract_path(inner, ctx, secrets).unwrap_or(Value::Null);
                }
            }
            Value::String(render_template_string(s, ctx, secrets))
        }
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|v| resolve_inner(v, ctx, secrets)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), resolve_inner(v, ctx, secrets));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn render_template_string(template: &str, ctx: &EvalContext<'_>, secrets: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 2..];
        if let Some(end) = after_start.find("}}") {
            let expr = after_start[..end].trim();
            if let Some(val) = extract_path(expr, ctx, secrets) {
                match val {
                    Value::String(s) => out.push_str(&s),
                    Value::Null => {}
                    other => out.push_str(&other.to_string()),
                }
            }
            rest = &after_start[end + 2..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn split_head_segment(path: &str) -> (&str, &str) {
    match path.find('.') {
        Some(idx) => (&path[..idx], &path[idx + 1..]),
        None => (path, ""),
    }
}

fn as_f64(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}
