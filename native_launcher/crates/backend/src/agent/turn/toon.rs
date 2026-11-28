//! TOON, the token-light text tool results reach the model in: the `toon_format` encoder
//! the Python backend calls (`encode(obj, {"delimiter": "\t", "indent": 2})`), per the TOON
//! spec. The parity test holds it to Python's output.

use serde_json::{Map, Number, Value};

const DELIM: char = '\t';
const INDENT: &str = "  ";

/// One envelope as TOON text.
pub fn encode(obj: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    object(obj, 0, &mut lines);
    lines.join("\n")
}

fn pad(depth: usize) -> String {
    INDENT.repeat(depth)
}

fn number(n: &Number) -> String {
    if n.is_i64() || n.is_u64() {
        return n.to_string();
    }
    match n.as_f64() {
        Some(f) if f == 0.0 => "0".into(),
        // Display never prints an exponent, and prints 1.0 as "1".
        Some(f) if f.is_finite() => format!("{f}"),
        _ => "null".into(),
    }
}

fn numeric_like(s: &str) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    if body.len() > 1 && body.starts_with('0') && body.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((int, frac)) => digits(int) && digits(frac),
        None => digits(mantissa),
    };
    let exponent_ok = exponent.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e)));
    mantissa_ok && exponent_ok
}

fn needs_quotes(s: &str) -> bool {
    s.is_empty()
        || s.trim() != s
        || matches!(s, "true" | "false" | "null")
        || numeric_like(s)
        || s.starts_with('-')
        || s.chars().any(|c| matches!(c, ':' | '"' | '\\' | '[' | ']' | '{' | '}') || c == DELIM || c.is_control())
}

fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn primitive(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number(n),
        Value::String(s) if needs_quotes(s) => quoted(s),
        Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

fn key(k: &str) -> String {
    let mut chars = k.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if first_ok && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') { k.to_string() } else { quoted(k) }
}

fn is_primitive(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

fn join(values: impl Iterator<Item = String>) -> String {
    values.collect::<Vec<_>>().join(&DELIM.to_string())
}

/// The fields of a list of objects that all share them and hold only primitives.
fn tabular(items: &[Value]) -> Option<Vec<String>> {
    let first = items.first()?.as_object()?;
    if first.is_empty() {
        return None;
    }
    let fields: Vec<String> = first.keys().cloned().collect();
    items
        .iter()
        .all(|item| item.as_object().is_some_and(|row| row.len() == fields.len() && fields.iter().all(|f| row.get(f).is_some_and(is_primitive))))
        .then_some(fields)
}

fn object(obj: &Map<String, Value>, depth: usize, lines: &mut Vec<String>) {
    for (k, v) in obj {
        field(&key(k), v, depth, lines);
    }
}

/// `name: value`, `name:` and its fields, or an array under `name` (`name` may be empty,
/// for an array inside a list).
fn field(name: &str, value: &Value, depth: usize, lines: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            lines.push(format!("{}{name}:", pad(depth)));
            object(map, depth + 1, lines);
        }
        Value::Array(items) => array(name, items, depth, lines, &pad(depth)),
        other => lines.push(format!("{}{name}: {}", pad(depth), primitive(other))),
    }
}

fn array(name: &str, items: &[Value], depth: usize, lines: &mut Vec<String>, lead: &str) {
    let n = items.len();
    if items.iter().all(is_primitive) {
        let values = join(items.iter().map(primitive));
        let sep = if values.is_empty() { "" } else { " " };
        lines.push(format!("{lead}{name}[{n}{DELIM}]:{sep}{values}"));
        return;
    }
    if let Some(fields) = tabular(items) {
        lines.push(format!("{lead}{name}[{n}{DELIM}]{{{}}}:", join(fields.iter().map(|f| key(f)))));
        for row in items.iter().filter_map(Value::as_object) {
            lines.push(format!("{}{}", pad(depth + 1), join(fields.iter().map(|f| primitive(&row[f])))));
        }
        return;
    }
    lines.push(format!("{lead}{name}[{n}{DELIM}]:"));
    for item in items {
        list_item(item, depth + 1, lines);
    }
}

fn list_item(item: &Value, depth: usize, lines: &mut Vec<String>) {
    let lead = format!("{}- ", pad(depth));
    match item {
        Value::Array(inner) => array("", inner, depth, lines, &lead),
        Value::Object(map) if map.is_empty() => lines.push(format!("{}-", pad(depth))),
        Value::Object(map) => {
            let mut fields = map.iter();
            if let Some((k, v)) = fields.next() {
                match v {
                    Value::Array(inner) => array(&key(k), inner, depth + 1, lines, &lead),
                    Value::Object(nested) => {
                        lines.push(format!("{lead}{}:", key(k)));
                        object(nested, depth + 2, lines);
                    }
                    other => lines.push(format!("{lead}{}: {}", key(k), primitive(other))),
                }
            }
            for (k, v) in fields {
                field(&key(k), v, depth + 1, lines);
            }
        }
        other => lines.push(format!("{lead}{}", primitive(other))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn toon(value: Value) -> String {
        encode(value.as_object().expect("an object"))
    }

    #[test]
    fn envelopes_encode_per_the_spec() {
        assert_eq!(toon(json!({"ok": false, "error": "User rejected destructive action"})), "ok: false\nerror: User rejected destructive action");
        assert_eq!(toon(json!({"a": "", "b": "true", "c": "12", "d": "-x", "e": "a:b", "f": 1.0, "g": 2.5})), "a: \"\"\nb: \"true\"\nc: \"12\"\nd: \"-x\"\ne: \"a:b\"\nf: 1\ng: 2.5");
        assert_eq!(toon(json!({"tags": ["a", "b c", 3]})), "tags[3\t]: a\tb c\t3");
        assert_eq!(toon(json!({"rows": [{"id": 1, "n": "x"}, {"id": 2, "n": "y"}]})), "rows[2\t]{id\tn}:\n  1\tx\n  2\ty");
        assert_eq!(toon(json!({"data": {"k": [], "o": {}}})), "data:\n  k[0\t]:\n  o:");
        assert_eq!(toon(json!({"m": [{"a": 1, "b": [1]}, 5]})), "m[2\t]:\n  - a: 1\n    b[1\t]: 1\n  - 5");
    }
}
