//! The node types that need nothing but their values (`runner.py`'s `_DATA_HANDLERS`
//! inputs, logic and text, `listops.py`, Inputs / Return / Branch): config, the values
//! wired in and the run's fields in, the step out. The runner adds id, type and label.
//! The file, mesh, image, document and model steps live in the child modules; steps
//! that call another service (agents, tools, UEFN, plugins, media) are `runner::steps`.

pub mod files;
pub mod glb;
pub mod images;
pub mod models;
pub mod pdf;

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::expr::{as_number, as_text, evaluate, truthy, Num};
use super::graph::{clean_pins, clean_type, text};
use crate::store::pyjson::{dumps, pystr};

pub type Fields = Map<String, Value>;

pub const RETURN_KEY: &str = "_returned";
const MAX_ITEMS: usize = 10_000;
const INPUT_TYPES: [&str; 12] = [
    "input.text", "input.number", "input.boolean", "input.json", "input.image", "input.images", "input.audio", "input.video", "input.mesh", "input.pdf", "input.svg", "input.file",
];
const LIST_TYPES: [&str; 6] = ["list.make", "list.get", "list.count", "list.join", "list.filter", "list.map"];
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{\{\s*([\w.\-]+)\s*\}\}").expect("placeholder pattern"));

// --------------------------------------------------------------------------- fields

/// `_payload_get`: a dotted field of the run (`card.art.prompt`), '' for all of it.
pub fn payload_get(payload: &Fields, field: &str) -> Value {
    if field.is_empty() {
        return Value::Object(payload.clone());
    }
    let mut cur = Value::Object(payload.clone());
    for part in field.split('.') {
        cur = match cur {
            Value::Object(mut fields) => fields.remove(part).unwrap_or(Value::Null),
            _ => return Value::Null,
        };
    }
    cur
}

/// `runner._as_text`: '' for nothing, JSON for lists and objects, else Python's `str`.
pub fn py_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Array(_) | Value::Object(_) => dumps(value),
        other => pystr(other),
    }
}

/// `_template`: `{{field.path}}` alone keeps the value's type, inside text becomes text.
pub fn template(value: &Value, payload: &Fields) -> Value {
    match value {
        Value::Object(fields) => Value::Object(fields.iter().map(|(k, v)| (k.clone(), template(v, payload))).collect()),
        Value::Array(items) => Value::Array(items.iter().map(|v| template(v, payload)).collect()),
        Value::String(s) => {
            let trimmed = s.trim();
            if let Some(whole) = PLACEHOLDER.captures(trimmed).filter(|c| c.get(0).is_some_and(|m| m.start() == 0 && m.end() == trimmed.len())) {
                return payload_get(payload, &whole[1]);
            }
            Value::String(PLACEHOLDER.replace_all(s, |c: &regex::Captures| py_text(&payload_get(payload, &c[1]))).into_owned())
        }
        other => other.clone(),
    }
}

/// `_named_rows`: the rows of an Inputs / Return list that have a name.
pub fn named_rows(raw: Option<&Value>) -> Vec<(String, Fields)> {
    raw.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|row| Some(text(row.get("name"))).map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).map(|n| (n, row.clone())))
        .collect()
}

fn scope_of(inputs: &Fields, payload: &Fields) -> Fields {
    let mut scope: Fields = payload.iter().filter(|(k, _)| !k.starts_with('_')).map(|(k, v)| (k.clone(), v.clone())).collect();
    scope.extend(inputs.iter().map(|(k, v)| (k.clone(), v.clone())));
    scope
}

/// `_expression_scope`: the run's fields (not the `_` ones), then the node's inputs.
pub fn expression_scope(inputs: &Fields, payload: &Fields) -> Fields {
    scope_of(inputs, payload)
}

// --------------------------------------------------------------------------- pins

const NAMED_INPUTS: [(&str, &str, [&str; 2]); 4] =
    [("logic.if", "any", ["value", ""]), ("logic.expression", "any", ["a", "b"]), ("text.template", "text", ["a", "b"]), ("list.make", "any", ["a", "b"])];

fn names(raw: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for row in raw.and_then(Value::as_array).into_iter().flatten() {
        let name = match row {
            Value::Object(o) => text(o.get("name")),
            other => text(Some(other)),
        };
        let name = name.trim().to_string();
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

fn typed(raw: Option<&Value>) -> Fields {
    raw.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object).map(|r| (text(r.get("name")).trim().to_string(), json!(clean_type(r.get("type"))))).collect()
}

fn pin(name: &str, kind: &str) -> Value {
    json!({"id": name, "label": name, "type": kind})
}

/// `pins.node_pins`: `{"exec", "inputs", "outputs"}` of one node on a graph.
pub fn node_pins(node: &Value, spec: Option<&Value>, signature: &mut dyn FnMut(&str) -> Option<Value>) -> Value {
    let spec = spec.cloned().unwrap_or_else(|| json!({}));
    let ntype = text(node.get("type"));
    let cfg = node.get("config").filter(|c| c.is_object()).cloned().unwrap_or_else(|| json!({}));
    let mut inputs = clean_pins(spec.get("inputs"));
    let mut outputs = clean_pins(spec.get("outputs"));
    if ntype == "code.js" {
        let declared = cfg.get("pins").filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({}));
        return json!({"exec": declared.get("exec") != Some(&Value::Bool(false)), "inputs": clean_pins(declared.get("inputs")), "outputs": clean_pins(declared.get("outputs"))});
    }
    match ntype.as_str() {
        "flow.input" => {
            let types = typed(cfg.get("inputs"));
            outputs = Value::Array(names(cfg.get("inputs")).iter().map(|n| pin(n, types.get(n).and_then(Value::as_str).unwrap_or("any"))).collect());
        }
        "flow.output" => {
            let types = typed(cfg.get("outputs"));
            inputs = Value::Array(names(cfg.get("outputs")).iter().map(|n| pin(n, types.get(n).and_then(Value::as_str).unwrap_or("any"))).collect());
        }
        "workflow.call" => {
            let sig = signature(&text(cfg.get("workflow_id"))).unwrap_or_else(|| json!({}));
            inputs = Value::Array(
                sig.get("inputs").and_then(Value::as_array).into_iter().flatten().filter(|r| r.get("name").is_some_and(crate::store::pyjson::truthy)).map(|r| pin(&text(r.get("name")), &clean_type(r.get("type")))).collect(),
            );
            outputs = Value::Array(sig.get("outputs").and_then(Value::as_array).into_iter().flatten().map(|n| pin(&text(Some(n)), &clean_type(sig.get("output_types").and_then(|t| t.get(text(Some(n))))))).collect());
        }
        "llm.extract" => {
            let taken: Vec<String> = outputs.as_array().into_iter().flatten().map(|p| text(p.get("id"))).collect();
            let more: Vec<Value> = names(cfg.get("names")).iter().filter(|n| !taken.contains(n)).map(|n| pin(n, "any")).collect();
            if let Value::Array(list) = &mut outputs {
                list.extend(more);
            }
        }
        _ => {
            if let Some((_, kind, defaults)) = NAMED_INPUTS.iter().find(|(t, _, _)| *t == ntype) {
                let mut list = names(cfg.get("names"));
                if list.is_empty() {
                    list = defaults.iter().filter(|d| !d.is_empty()).map(|d| d.to_string()).collect();
                }
                inputs = Value::Array(list.iter().map(|n| pin(n, kind)).collect());
            }
        }
    }
    json!({"exec": spec.get("exec") != Some(&Value::Bool(false)), "inputs": inputs, "outputs": outputs})
}

// --------------------------------------------------------------------------- handlers

fn outs(outputs: Value) -> Fields {
    let mut step = Fields::new();
    step.insert("ok".into(), json!(true));
    step.insert("outputs".into(), outputs);
    step
}

/// `_file_refs`: picked files as `{kind, path, name}`.
fn file_refs(raw: &Value, kind: &str) -> Vec<Value> {
    let items: Vec<Value> = match raw {
        Value::Array(list) => list.clone(),
        other if crate::store::pyjson::truthy(other) => vec![other.clone()],
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        let path = match &item {
            Value::Object(o) => o.get("path").cloned().unwrap_or(Value::Null),
            other => other.clone(),
        };
        if !crate::store::pyjson::truthy(&path) {
            continue;
        }
        let path = pystr(&path);
        let name = match item.get("name").filter(|n| crate::store::pyjson::truthy(n)) {
            Some(n) => pystr(n),
            None => path.replace('\\', "/").rsplit('/').next().unwrap_or_default().to_string(),
        };
        out.push(json!({"kind": kind, "path": path, "name": name}));
    }
    out
}

pub fn input_value(ntype: &str, cfg: &Fields) -> Result<Value, String> {
    let raw = cfg.get("value").cloned().unwrap_or(Value::Null);
    Ok(match ntype {
        "input.text" => json!({"text": if raw.is_null() { String::new() } else { pystr(&raw) }}),
        "input.number" => json!({"number": as_number(&raw).value()}),
        "input.boolean" => json!({"value": matches!(&raw, Value::Bool(true)) || matches!(raw.as_str(), Some("true" | "yes" | "1")) || raw.as_f64() == Some(1.0)}),
        "input.json" => match &raw {
            Value::String(s) if s.trim().is_empty() => json!({"value": null}),
            Value::String(s) => json!({"value": serde_json::from_str::<Value>(s).map_err(|why| format!("That isn't valid JSON: {why}"))?}),
            other => json!({"value": other}),
        },
        _ => {
            let kind = ntype.split_once('.').map_or("", |(_, k)| k);
            if kind == "images" {
                json!({"images": file_refs(&raw, "image")})
            } else {
                let refs = file_refs(&raw, kind);
                let mut out = Fields::new();
                out.insert(kind.into(), refs.into_iter().next().unwrap_or(Value::Null));
                Value::Object(out)
            }
        }
    })
}

/// `_value_contains`.
pub fn value_contains(value: &Value, needle: &str) -> bool {
    if needle.is_empty() {
        return crate::store::pyjson::truthy(value);
    }
    match value {
        Value::Array(items) => items.iter().any(|i| value_contains(i, needle)),
        Value::Object(fields) => {
            let blob = fields.values().map(pystr).collect::<Vec<_>>().join(" ");
            blob.contains(needle) || pystr(value).contains(needle)
        }
        Value::Null => false,
        other => pystr(other).contains(needle),
    }
}

fn compare(cfg: &Fields, inputs: &Fields) -> Result<bool, String> {
    let (a, b) = (inputs.get("a").cloned().unwrap_or(Value::Null), inputs.get("b").cloned().unwrap_or(Value::Null));
    let loose = |a: &Value, b: &Value| -> Result<bool, String> {
        let scope: Fields = [("a".to_string(), a.clone()), ("b".to_string(), b.clone())].into_iter().collect();
        Ok(truthy(&evaluate("a == b", &scope)?))
    };
    Ok(match text(cfg.get("op")).as_str() {
        "not_equals" => !loose(&a, &b)?,
        op @ ("greater" | "less") => match (&a, &b) {
            (Value::String(x), Value::String(y)) => if op == "greater" { x > y } else { x < y },
            _ => {
                let (x, y) = (as_number(&a).f(), as_number(&b).f());
                if op == "greater" { x > y } else { x < y }
            }
        },
        "contains" => value_contains(&a, &as_text(&b)),
        "starts" => as_text(&a).starts_with(&as_text(&b)),
        "matches" => Regex::new(&as_text(&b)).map_err(|why| format!("B isn't a valid pattern: {why}"))?.is_match(&as_text(&a)),
        "empty" => match &a {
            Value::Null => true,
            Value::String(s) => s.is_empty(),
            Value::Array(l) => l.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        },
        _ => loose(&a, &b)?,
    })
}

/// `listops.as_list`: a list as is, JSON text of a list, else one item.
pub fn as_list(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        Value::Null => Vec::new(),
        Value::String(s) if s.is_empty() => Vec::new(),
        Value::String(s) if s.trim().starts_with('[') => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(items)) => items,
            _ => vec![value.clone()],
        },
        Value::Object(fields) if !fields.get("path").is_some_and(crate::store::pyjson::truthy) => fields.values().cloned().collect(),
        other => vec![other.clone()],
    }
}

fn each(cfg: &Fields, inputs: &Fields, payload: &Fields) -> Result<Vec<(Value, Value)>, String> {
    let source = text(cfg.get("expression")).trim().to_string();
    if source.is_empty() {
        return Err("Write the expression in the details: item is each value, index its place.".into());
    }
    let items = as_list(inputs.get("list").unwrap_or(&Value::Null));
    if items.len() > MAX_ITEMS {
        return Err(format!("That list has {} items; the most is {MAX_ITEMS}.", items.len()));
    }
    let mut base: Fields = payload.iter().filter(|(k, _)| !k.starts_with('_')).map(|(k, v)| (k.clone(), v.clone())).collect();
    base.extend(inputs.iter().filter(|(k, _)| *k != "list").map(|(k, v)| (k.clone(), v.clone())));
    let mut out = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let mut scope = base.clone();
        scope.insert("item".into(), item.clone());
        scope.insert("index".into(), json!(index));
        scope.insert("items".into(), Value::Array(items.clone()));
        out.push((item.clone(), evaluate(&source, &scope)?));
    }
    Ok(out)
}

fn list_node(ntype: &str, cfg: &Fields, inputs: &Fields, payload: &Fields) -> Result<Fields, String> {
    let list = inputs.get("list").cloned().unwrap_or(Value::Null);
    Ok(match ntype {
        "list.make" => {
            let mut order: Vec<String> = cfg.get("names").and_then(Value::as_array).into_iter().flatten().map(pystr).collect();
            if order.is_empty() {
                order = inputs.keys().cloned().collect();
            }
            outs(json!({"list": order.iter().filter_map(|n| inputs.get(n).filter(|v| !v.is_null()).cloned()).collect::<Vec<_>>()}))
        }
        "list.get" => {
            let items = as_list(&list);
            let raw = inputs.get("index").or(cfg.get("index")).cloned().unwrap_or(json!(0));
            let index = as_number(if raw.is_null() || raw == json!("") { &Value::Null } else { &raw });
            let whole = match index {
                Num::I(i) => Some(i),
                Num::F(f) if f.is_finite() && f.fract() == 0.0 => Some(f as i64),
                _ => None,
            };
            let Some(index) = whole else { return Err(format!("Index must be a whole number, not {}.", as_text(&raw))) };
            if items.is_empty() {
                return Err("The list is empty.".into());
            }
            let size = items.len() as i64;
            if !(-size <= index && index < size) {
                return Err(format!("There is no item {index}: the list has {size} (first is 0, last is -1)."));
            }
            outs(json!({"item": items[(if index < 0 { index + size } else { index }) as usize]}))
        }
        "list.count" => {
            let size = match &list {
                Value::String(s) if !s.trim().starts_with('[') => s.chars().count(),
                Value::Object(o) if !o.get("path").is_some_and(crate::store::pyjson::truthy) => o.len(),
                other => as_list(other).len(),
            };
            outs(json!({"count": size}))
        }
        "list.join" => {
            let raw = inputs.get("separator").or(cfg.get("separator")).cloned().unwrap_or(Value::Null);
            let sep = if raw.is_null() { ", ".to_string() } else { pystr(&raw).replace("\\n", "\n") };
            outs(json!({"text": as_list(&list).iter().map(as_text).collect::<Vec<_>>().join(&sep)}))
        }
        "list.filter" => {
            let kept: Vec<Value> = each(cfg, inputs, payload)?.into_iter().filter(|(_, v)| truthy(v)).map(|(i, _)| i).collect();
            outs(json!({"count": kept.len(), "list": kept}))
        }
        _ => outs(json!({"list": each(cfg, inputs, payload)?.into_iter().map(|(_, v)| v).collect::<Vec<_>>()})),
    })
}

/// `_eval_branch`: a Branch in data mode.
fn eval_branch(cfg: &Fields, payload: &Fields) -> bool {
    let field = text(cfg.get("field")).trim().to_string();
    let value = payload_get(payload, &field);
    let op = text(cfg.get("op")).trim().to_lowercase();
    if op == "exists" {
        return !matches!(&value, Value::Null) && value != json!("") && value != json!([]) && value != json!({});
    }
    if op == "contains" || cfg.get("contains").is_some_and(crate::store::pyjson::truthy) {
        let needle = cfg.get("contains").filter(|c| crate::store::pyjson::truthy(c)).or(cfg.get("equals")).map(|v| text(Some(v))).unwrap_or_default();
        return value_contains(&value, &needle);
    }
    if cfg.contains_key("equals") && !text(cfg.get("equals")).is_empty() {
        return pystr(&value).trim().to_lowercase() == pystr(&cfg["equals"]).trim().to_lowercase();
    }
    crate::store::pyjson::truthy(&value)
}

/// `_output_node`: the return values, a wired pin first, else its value.
pub fn output_node(cfg: &Fields, payload: &Fields, wired: &Fields) -> Fields {
    let mut values = payload.get(RETURN_KEY).and_then(Value::as_object).cloned().unwrap_or_default();
    for (name, row) in named_rows(cfg.get("outputs")) {
        let raw = row.get("value").cloned().unwrap_or(Value::Null);
        let value = if let Some(v) = wired.get(&name) {
            v.clone()
        } else if raw.is_null() || raw == json!("") {
            payload.get(&name).cloned().unwrap_or(Value::Null)
        } else {
            template(&raw, payload)
        };
        values.insert(name, value);
    }
    let mut result = Fields::new();
    result.insert(RETURN_KEY.into(), Value::Object(values));
    let mut step = Fields::new();
    step.insert("ok".into(), json!(true));
    step.insert("result".into(), Value::Object(result));
    step
}

/// `_input_node`: each declared input, the value passed in, else its default.
pub fn input_node(cfg: &Fields, payload: &Fields) -> Fields {
    let mut values = Fields::new();
    for (name, row) in named_rows(cfg.get("inputs")) {
        let passed = payload.get(&name).cloned().unwrap_or(Value::Null);
        let value = if passed.is_null() || passed == json!("") {
            json!(row.get("default").filter(|d| crate::store::pyjson::truthy(d)).map(pystr).unwrap_or_default())
        } else {
            passed
        };
        values.insert(name, value);
    }
    let mut step = Fields::new();
    step.insert("ok".into(), json!(true));
    step.insert("result".into(), Value::Object(values.clone()));
    step.insert("outputs".into(), Value::Object(values));
    step
}

/// One node of the types here, or None when it is not one of them. Err: what the person
/// wrote or wired is wrong (the step fails with it).
pub fn run(ntype: &str, cfg: &Fields, inputs: &Fields, payload: &Fields) -> Option<Result<Fields, String>> {
    let scope = || scope_of(inputs, payload);
    Some(match ntype {
        t if INPUT_TYPES.contains(&t) => input_value(t, cfg).map(|o| {
            let mut step = outs(o.clone());
            step.insert("result".into(), o);
            step
        }),
        "logic.if" => evaluate(&text(cfg.get("expression")), &scope()).map(|v| {
            let result = truthy(&v);
            let mut step = outs(json!({"result": result}));
            step.insert("branch".into(), json!(result));
            step.insert("result".into(), json!({"result": result}));
            step
        }),
        "logic.expression" => evaluate(&text(cfg.get("expression")), &scope()).map(|v| outs(json!({"result": v}))),
        "logic.compare" => compare(cfg, inputs).map(|r| outs(json!({"result": r}))),
        "text.template" => {
            let mut body = text(cfg.get("template"));
            if body.trim().is_empty() {
                body = inputs.keys().map(|n| format!("{{{{{n}}}}}")).collect::<Vec<_>>().join(" ");
            }
            let mut fields = payload.clone();
            fields.extend(inputs.iter().map(|(k, v)| (k.clone(), v.clone())));
            Ok(outs(json!({"text": py_text(&template(&Value::String(body), &fields))})))
        }
        "util.preview" => Ok(outs(json!({"value": inputs.get("value").cloned().unwrap_or(Value::Null)}))),
        t if LIST_TYPES.contains(&t) => list_node(t, cfg, inputs, payload),
        "flow.branch" if text(cfg.get("mode")).trim().to_lowercase() == "agent" => return None,
        "flow.branch" => {
            let branch = eval_branch(cfg, payload);
            let mut step = Fields::new();
            step.insert("ok".into(), json!(true));
            step.insert("branch".into(), json!(branch));
            step.insert("result".into(), json!({"branch": branch}));
            Ok(step)
        }
        "flow.end" => Ok([("ok".to_string(), json!(true)), ("result".to_string(), json!({"ended": true}))].into_iter().collect()),
        "flow.input" => Ok(input_node(cfg, payload)),
        "flow.output" => Ok(output_node(cfg, payload, inputs)),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(v: Value) -> Fields {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn templates_keep_types_alone() {
        let payload = f(json!({"items": [1, 2], "n": {"x": "y"}, "flag": true}));
        assert_eq!(template(&json!("{{ items }}"), &payload), json!([1, 2]));
        assert_eq!(template(&json!("got {{n.x}} {{flag}} {{none}}"), &payload), json!("got y True "));
        assert_eq!(template(&json!({"a": ["{{n}}"]}), &payload), json!({"a": [{"x": "y"}]}));
    }

    #[test]
    fn nodes_answer_like_python() {
        let none = Fields::new();
        let step = run("logic.compare", &f(json!({"op": "greater"})), &f(json!({"a": "10", "b": 9})), &none).unwrap().unwrap();
        assert_eq!(step["outputs"], json!({"result": true}));
        let step = run("list.get", &none, &f(json!({"list": "[1,2,3]", "index": -1})), &none).unwrap().unwrap();
        assert_eq!(step["outputs"], json!({"item": 3}));
        assert_eq!(run("list.get", &none, &f(json!({"list": [], "index": 0})), &none).unwrap(), Err("The list is empty.".into()));
        let step = run("flow.input", &f(json!({"inputs": [{"name": "topic", "default": 3}]})), &none, &none).unwrap().unwrap();
        assert_eq!(step["outputs"], json!({"topic": "3"}));
        assert!(run("llm.ask", &none, &none, &none).is_none());
    }
}
