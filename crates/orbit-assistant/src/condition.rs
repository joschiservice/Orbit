//! Condition evaluation and `{{path}}` templates over a task context.
//!
//! The context is a JSON object, normally `{ "result": .., "event": .., "last": .., "diff": "..",
//! "fuzzy": {..} }`. Paths are dotted (`result.items.0.title`); numeric segments index arrays.
//! Evaluation is total: missing paths never panic, they just make comparisons false.

use orbit_core::{Cmp, Condition};
use serde_json::Value;

/// Look up a dotted path. An empty path returns the whole context.
pub fn lookup<'a>(ctx: &'a Value, path: &str) -> Option<&'a Value> {
    let path = path.trim();
    if path.is_empty() {
        return Some(ctx);
    }
    let mut cur = ctx;
    for seg in path.split('.') {
        cur = match cur {
            Value::Object(m) => m.get(seg)?,
            Value::Array(a) => {
                let i: usize = seg.parse().ok()?;
                a.get(i)?
            }
            _ => return None,
        };
    }
    Some(cur)
}

/// Evaluate a condition. `Changed` compares `path` against the same path with its first
/// segment (`result`) replaced by `last`; it is false when there is no previous value.
pub fn evaluate(cond: &Condition, ctx: &Value) -> bool {
    match cond {
        Condition::Compare { path, cmp, value } => match lookup(ctx, path) {
            Some(v) => compare(v, *cmp, value),
            // A missing value behaves like null.
            None => match cmp {
                Cmp::Eq => value.is_null(),
                Cmp::Ne => !value.is_null(),
                _ => false,
            },
        },
        Condition::Contains { path, needle } => match lookup(ctx, path) {
            Some(Value::String(s)) => s.to_lowercase().contains(&needle.to_lowercase()),
            Some(Value::Array(a)) => a.iter().any(|x| match x {
                Value::String(s) => {
                    s.to_lowercase() == needle.to_lowercase()
                        || s.to_lowercase().contains(&needle.to_lowercase())
                }
                other => scalar_string(other)
                    .map(|s| s.eq_ignore_ascii_case(needle))
                    .unwrap_or(false),
            }),
            Some(other) => scalar_string(other)
                .map(|s| s.to_lowercase().contains(&needle.to_lowercase()))
                .unwrap_or(false),
            None => false,
        },
        Condition::Changed { path } => {
            let Some(last_path) = last_path_for(path) else {
                return false;
            };
            let Some(prev) = lookup(ctx, &last_path) else {
                return false;
            };
            if prev.is_null() {
                return false;
            }
            match lookup(ctx, path) {
                Some(cur) => cur != prev,
                None => false,
            }
        }
        Condition::Exists { path } => lookup(ctx, path).map(|v| !v.is_null()).unwrap_or(false),
        Condition::And { all } => all.iter().all(|c| evaluate(c, ctx)),
        Condition::Or { any } => any.iter().any(|c| evaluate(c, ctx)),
        Condition::Not { cond } => !evaluate(cond, ctx),
    }
}

/// `result.hash` → `last.hash`; `last.x` and paths without a `result.` root have no
/// previous counterpart except when they are written relative to the result (`hash`).
fn last_path_for(path: &str) -> Option<String> {
    let path = path.trim();
    if let Some(rest) = path.strip_prefix("result.") {
        return Some(format!("last.{rest}"));
    }
    if path == "result" {
        return Some("last".into());
    }
    if path.starts_with("last") || path.starts_with("event") {
        return None;
    }
    // Bare path relative to the result.
    Some(format!("last.{path}"))
}

fn as_number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(_) => None,
        _ => None,
    }
}

fn scalar_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn compare(actual: &Value, cmp: Cmp, expected: &Value) -> bool {
    // Numeric comparison when both sides are numeric (numbers or numeric strings).
    if let (Some(a), Some(b)) = (as_number(actual), as_number(expected)) {
        // Two strings are only compared numerically for ordering ("10" > "9").
        let both_strings =
            matches!(actual, Value::String(_)) && matches!(expected, Value::String(_));
        if !both_strings || !matches!(cmp, Cmp::Eq | Cmp::Ne) {
            return ord(a, cmp, b);
        }
    }
    match cmp {
        Cmp::Eq => loose_eq(actual, expected),
        Cmp::Ne => !loose_eq(actual, expected),
        _ => match (actual, expected) {
            (Value::String(a), Value::String(b)) => {
                let o = a.cmp(b);
                match cmp {
                    Cmp::Gt => o.is_gt(),
                    Cmp::Gte => o.is_ge(),
                    Cmp::Lt => o.is_lt(),
                    Cmp::Lte => o.is_le(),
                    _ => unreachable!(),
                }
            }
            // Ordering over arrays/objects: compare lengths.
            (Value::Array(a), _) => as_number(expected)
                .map(|b| ord(a.len() as f64, cmp, b))
                .unwrap_or(false),
            _ => false,
        },
    }
}

fn ord(a: f64, cmp: Cmp, b: f64) -> bool {
    match cmp {
        Cmp::Gt => a > b,
        Cmp::Gte => a >= b,
        Cmp::Lt => a < b,
        Cmp::Lte => a <= b,
        Cmp::Eq => a == b,
        Cmp::Ne => a != b,
    }
}

fn loose_eq(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (Value::String(x), Value::String(y)) => x.trim().eq_ignore_ascii_case(y.trim()),
        (Value::String(x), Value::Bool(y)) | (Value::Bool(y), Value::String(x)) => {
            x.trim().eq_ignore_ascii_case(&y.to_string())
        }
        (Value::String(x), Value::Number(y)) | (Value::Number(y), Value::String(x)) => x
            .trim()
            .parse::<f64>()
            .ok()
            .zip(y.as_f64())
            .map(|(p, q)| p == q)
            .unwrap_or(false),
        _ => false,
    }
}

/// Render `{{path}}` placeholders. Strings are inserted verbatim, other values as JSON;
/// missing values render as an empty string. `{{ path }}` (with spaces) is accepted.
pub fn render(template: &str, ctx: &Value) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let path = after[..end].trim();
                if let Some(v) = lookup(ctx, path) {
                    out.push_str(&value_to_text(v));
                }
                rest = &after[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn value_to_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Render every string inside a JSON value. A string that is exactly one placeholder
/// (`"{{result.count}}"`) is replaced by the raw value (keeps numbers/objects typed).
pub fn render_value(v: &Value, ctx: &Value) -> Value {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with("{{")
                && t.ends_with("}}")
                && !t[2..t.len() - 2].contains("{{")
                && t.matches("}}").count() == 1
            {
                let path = t[2..t.len() - 2].trim();
                return lookup(ctx, path).cloned().unwrap_or(Value::Null);
            }
            Value::String(render(s, ctx))
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| render_value(x, ctx)).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (k.clone(), render_value(x, ctx)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx() -> Value {
        json!({
            "result": {"count": 3, "hash": "b", "status": "200", "title": "Widget – In Stock",
                       "items": [{"title": "first"}, {"title": "second"}], "tags": ["Tax", "Letter"], "ok": true, "price": "19.99"},
            "last": {"count": 2, "hash": "a"},
            "event": {"name": "paperless.document_added", "payload": {"title": "Steuerbescheid", "url": "http://p/1", "correspondent": "Finanzamt"}},
            "diff": "- Sold out\n+ In stock",
            "fuzzy": {"match": true, "reason": "it says in stock"}
        })
    }

    fn cmp(path: &str, c: Cmp, v: Value) -> Condition {
        Condition::Compare {
            path: path.into(),
            cmp: c,
            value: v,
        }
    }

    #[test]
    fn lookup_paths() {
        let c = ctx();
        assert_eq!(lookup(&c, "result.count"), Some(&json!(3)));
        assert_eq!(lookup(&c, "result.items.1.title"), Some(&json!("second")));
        assert_eq!(lookup(&c, "result.items.9.title"), None);
        assert_eq!(lookup(&c, "result.items.x"), None);
        assert_eq!(lookup(&c, "result.count.deeper"), None);
        assert_eq!(lookup(&c, "nope"), None);
        assert_eq!(lookup(&c, ""), Some(&c));
    }

    #[test]
    fn numeric_and_string_compare() {
        let c = ctx();
        assert!(evaluate(&cmp("result.count", Cmp::Gt, json!(2)), &c));
        assert!(evaluate(&cmp("result.count", Cmp::Gte, json!(3)), &c));
        assert!(!evaluate(&cmp("result.count", Cmp::Lt, json!(3)), &c));
        assert!(evaluate(&cmp("result.count", Cmp::Lte, json!(3.0)), &c));
        assert!(evaluate(&cmp("result.count", Cmp::Eq, json!(3)), &c));
        assert!(evaluate(&cmp("result.count", Cmp::Ne, json!(4)), &c));
        // numeric strings compare numerically against numbers
        assert!(evaluate(&cmp("result.status", Cmp::Eq, json!(200)), &c));
        assert!(evaluate(&cmp("result.price", Cmp::Lt, json!(20)), &c));
        assert!(
            evaluate(&cmp("result.price", Cmp::Gt, json!("9.5")), &c),
            "numeric strings order numerically"
        );
        // strings: case-insensitive equality
        assert!(evaluate(
            &cmp("event.payload.correspondent", Cmp::Eq, json!("finanzamt")),
            &c
        ));
        assert!(evaluate(
            &cmp("event.payload.title", Cmp::Gt, json!("A")),
            &c
        ));
        assert!(evaluate(&cmp("result.ok", Cmp::Eq, json!(true)), &c));
        assert!(evaluate(&cmp("result.ok", Cmp::Eq, json!("true")), &c));
        // arrays order by length
        assert!(evaluate(&cmp("result.items", Cmp::Gte, json!(2)), &c));
    }

    #[test]
    fn missing_paths() {
        let c = ctx();
        assert!(!evaluate(&cmp("result.missing", Cmp::Gt, json!(1)), &c));
        assert!(!evaluate(&cmp("result.missing", Cmp::Eq, json!(1)), &c));
        assert!(evaluate(&cmp("result.missing", Cmp::Eq, Value::Null), &c));
        assert!(evaluate(&cmp("result.missing", Cmp::Ne, json!(1)), &c));
        assert!(!evaluate(
            &Condition::Exists {
                path: "result.missing".into()
            },
            &c
        ));
        assert!(evaluate(
            &Condition::Exists {
                path: "result.items.0".into()
            },
            &c
        ));
        assert!(!evaluate(
            &Condition::Contains {
                path: "result.missing".into(),
                needle: "x".into()
            },
            &c
        ));
    }

    #[test]
    fn contains() {
        let c = ctx();
        assert!(evaluate(
            &Condition::Contains {
                path: "result.title".into(),
                needle: "in stock".into()
            },
            &c
        ));
        assert!(!evaluate(
            &Condition::Contains {
                path: "result.title".into(),
                needle: "sold out".into()
            },
            &c
        ));
        assert!(evaluate(
            &Condition::Contains {
                path: "result.tags".into(),
                needle: "tax".into()
            },
            &c
        ));
        assert!(evaluate(
            &Condition::Contains {
                path: "result.count".into(),
                needle: "3".into()
            },
            &c
        ));
    }

    #[test]
    fn changed() {
        let c = ctx();
        assert!(evaluate(
            &Condition::Changed {
                path: "result.hash".into()
            },
            &c
        ));
        assert!(evaluate(
            &Condition::Changed {
                path: "result.count".into()
            },
            &c
        ));
        assert!(evaluate(
            &Condition::Changed {
                path: "hash".into()
            },
            &json!({"hash": "b", "last": {"hash": "a"}})
        ));
        // first run: no last
        let first = json!({"result": {"hash": "a"}, "last": null});
        assert!(!evaluate(
            &Condition::Changed {
                path: "result.hash".into()
            },
            &first
        ));
        let first2 = json!({"result": {"hash": "a"}});
        assert!(!evaluate(
            &Condition::Changed {
                path: "result.hash".into()
            },
            &first2
        ));
        // unchanged
        let same = json!({"result": {"hash": "a"}, "last": {"hash": "a"}});
        assert!(!evaluate(
            &Condition::Changed {
                path: "result.hash".into()
            },
            &same
        ));
        // event paths have no previous value
        assert!(!evaluate(
            &Condition::Changed {
                path: "event.payload.title".into()
            },
            &c
        ));
        // path vanished from result: not a change we can see
        let gone = json!({"result": {}, "last": {"hash": "a"}});
        assert!(!evaluate(
            &Condition::Changed {
                path: "result.hash".into()
            },
            &gone
        ));
    }

    #[test]
    fn combinators() {
        let c = ctx();
        let t = cmp("result.count", Cmp::Eq, json!(3));
        let f = cmp("result.count", Cmp::Eq, json!(4));
        assert!(evaluate(
            &Condition::And {
                all: vec![t.clone(), t.clone()]
            },
            &c
        ));
        assert!(!evaluate(
            &Condition::And {
                all: vec![t.clone(), f.clone()]
            },
            &c
        ));
        assert!(evaluate(&Condition::And { all: vec![] }, &c));
        assert!(evaluate(
            &Condition::Or {
                any: vec![f.clone(), t.clone()]
            },
            &c
        ));
        assert!(!evaluate(&Condition::Or { any: vec![] }, &c));
        assert!(evaluate(&Condition::Not { cond: Box::new(f) }, &c));
    }

    #[test]
    fn condition_json_forms_roundtrip() {
        let c: Condition = serde_json::from_value(json!({"op": "and", "all": [
            {"op": "changed", "path": "result.hash"},
            {"op": "compare", "path": "result.count", "cmp": "gt", "value": 0},
            {"op": "not", "cond": {"op": "contains", "path": "result.text", "needle": "sold out"}}
        ]}))
        .unwrap();
        let ctx = json!({"result": {"hash": "2", "count": 1, "text": "Available"}, "last": {"hash": "1"}});
        assert!(evaluate(&c, &ctx));
    }

    #[test]
    fn templates() {
        let c = ctx();
        assert_eq!(render("Count: {{result.count}}", &c), "Count: 3");
        assert_eq!(render("{{diff}}", &c), "- Sold out\n+ In stock");
        assert_eq!(
            render("Because {{ fuzzy.reason }}.", &c),
            "Because it says in stock."
        );
        assert_eq!(
            render(
                "{{event.payload.title}} from {{event.payload.correspondent}}",
                &c
            ),
            "Steuerbescheid from Finanzamt"
        );
        assert_eq!(render("missing:[{{result.nope}}]", &c), "missing:[]");
        assert_eq!(
            render("obj {{result.items.0}}", &c),
            r#"obj {"title":"first"}"#
        );
        assert_eq!(
            render("unterminated {{result.count", &c),
            "unterminated {{result.count"
        );
        assert_eq!(render("no placeholders", &c), "no placeholders");
        assert_eq!(render("{{result.ok}}", &c), "true");
        assert_eq!(render("ünïcödé {{result.count}} ✓", &c), "ünïcödé 3 ✓");
    }

    #[test]
    fn render_values_keep_types() {
        let c = ctx();
        let v = render_value(
            &json!({"id": "{{result.count}}", "q": "title {{event.payload.title}}", "list": ["{{result.items}}"], "n": 5}),
            &c,
        );
        assert_eq!(v["id"], json!(3));
        assert_eq!(v["q"], json!("title Steuerbescheid"));
        assert_eq!(
            v["list"][0],
            json!([{"title": "first"}, {"title": "second"}])
        );
        assert_eq!(v["n"], json!(5));
        assert_eq!(
            render_value(&json!("{{a}} and {{b}}"), &json!({"a": 1, "b": 2})),
            json!("1 and 2")
        );
        assert_eq!(render_value(&json!("{{missing}}"), &json!({})), Value::Null);
    }
}
