//! SKILL.md / reference frontmatter (`backend/skills/frontmatter.py`): a minimal YAML
//! subset, top-level `key: value` scalars plus one-level nested maps.

use serde_json::{json, Map, Value};

use crate::store::pyjson::{dumps, pystr};

/// Python's `str.isspace`.
pub fn is_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

/// Python's `str.strip()`.
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// Python's `str.isdigit()` for the digits a version or id holds.
/// ponytail: ASCII digits only; Python also takes other scripts' digits.
pub fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// A file as `Path.read_text(encoding="utf-8")` gives it: universal newlines. Blocks.
#[allow(clippy::disallowed_methods)]
pub fn read(path: &std::path::Path) -> Option<String> {
    let raw = std::fs::read(path).ok()?;
    let text = String::from_utf8(raw).ok()?;
    Some(text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn parse_scalar(raw: &str) -> Value {
    let raw = strip(raw);
    if raw.starts_with('"') {
        return serde_json::from_str(raw).unwrap_or_else(|_| json!(raw.trim_matches('"')));
    }
    match raw {
        "true" | "True" => return json!(true),
        "false" | "False" => return json!(false),
        _ => {}
    }
    let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
    match raw.parse::<i64>() {
        Ok(n) if is_digits(digits) => json!(n),
        _ => json!(raw),
    }
}

/// `(frontmatter, body)`; missing or unterminated frontmatter is `({}, text)`.
pub fn parse(text: &str) -> (Map<String, Value>, String) {
    let lines: Vec<&str> = text.split('\n').collect();
    if strip(lines[0]) != "---" {
        return (Map::new(), text.to_string());
    }
    let mut meta = Map::new();
    let mut nested: Option<String> = None;
    for (i, line) in lines.iter().enumerate().skip(1) {
        if strip(line) == "---" {
            return (meta, lines[i + 1..].join("\n").trim_start_matches('\n').to_string());
        }
        if strip(line).is_empty() {
            continue;
        }
        if line.starts_with("  ") {
            if let Some(key) = &nested {
                if let Some((sub, raw)) = strip(line).split_once(':') {
                    if let Some(map) = meta.get_mut(key).and_then(Value::as_object_mut) {
                        map.insert(strip(sub).to_string(), parse_scalar(raw));
                    }
                }
                continue;
            }
        }
        let Some((key, raw)) = line.split_once(':') else { continue };
        let key = strip(key).to_string();
        if strip(raw).is_empty() {
            meta.insert(key.clone(), json!({}));
            nested = Some(key);
        } else {
            nested = None;
            meta.insert(key, parse_scalar(raw));
        }
    }
    (Map::new(), text.to_string())
}

/// `metadata:` as a map, or empty.
pub fn meta_map(meta: &Map<String, Value>) -> Map<String, Value> {
    meta.get("metadata").and_then(Value::as_object).cloned().unwrap_or_default()
}

/// `str(value or "")`.
pub fn text_or_empty(value: Option<&Value>) -> String {
    value.filter(|v| crate::store::pyjson::truthy(v)).map(pystr).unwrap_or_default()
}

fn plain_scalar(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "_./ -".contains(c))
}

fn dump_scalar(value: &Value) -> String {
    match value {
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        other => {
            let text = pystr(other);
            if plain_scalar(&text) { text } else { dumps(&json!(text)) }
        }
    }
}

/// `serialize_frontmatter(meta, body)`.
pub fn serialize(meta: &Map<String, Value>, body: &str) -> String {
    let mut lines = vec!["---".to_string()];
    let scalars: Vec<&String> = meta.iter().filter(|(_, v)| !v.is_object()).map(|(k, _)| k).collect();
    for key in ["name", "description", "license"] {
        if let Some(key) = scalars.iter().find(|k| k.as_str() == key) {
            lines.push(format!("{key}: {}", dump_scalar(&meta[key.as_str()])));
        }
    }
    for key in scalars.iter().filter(|k| !["name", "description", "license"].contains(&k.as_str())) {
        lines.push(format!("{key}: {}", dump_scalar(&meta[key.as_str()])));
    }
    for (key, value) in meta {
        if let Some(map) = value.as_object().filter(|m| !m.is_empty()) {
            lines.push(format!("{key}:"));
            lines.extend(map.iter().map(|(sub, v)| format!("  {sub}: {}", dump_scalar(v))));
        }
    }
    lines.push("---".into());
    format!("{}\n\n{}\n", lines.join("\n"), strip(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pythons_subset() {
        let (meta, body) = parse("---\nname: x\ndescription: \"a: b\"\nmetadata:\n  order: 3\n  label: L\n  on: true\n---\n\n# Body\n");
        assert_eq!(Value::Object(meta), json!({"name": "x", "description": "a: b", "metadata": {"order": 3, "label": "L", "on": true}}));
        assert_eq!(body, "# Body\n");
        assert_eq!(parse("---\nname: x\n").0.len(), 0);
        assert_eq!(parse("no front").1, "no front");
        let (meta, _) = parse("---\nname: x\n---\n");
        assert_eq!(serialize(&meta, "b"), "---\nname: x\n---\n\nb\n");
    }
}
