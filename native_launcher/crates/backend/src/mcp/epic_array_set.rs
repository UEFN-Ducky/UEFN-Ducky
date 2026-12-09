//! Epic `SetProperties` writes Unreal's array differ refuses (`backend/mcp_plugins/epic_array_set.py`).
//!
//! SetObjectProperties raises `ArrayAdd: elements changed alongside the size change;
//! insertion points are ambiguous` when `perInstanceSMData` (or its custom data) changes
//! length and values in one call: the array is emptied first, then written.
//!
//! ponytail: only these two HISM/ISM instance arrays are split. Other ArrayAdd ambiguities
//! still need a manual clear: widening this would blank unrelated arrays (materials,
//! components) if the second write failed.

use serde_json::{Map, Value};

use crate::store::pyjson::dumps_ascii;

pub const MARKER: &str = "# ducky:instance-array-clear\n";

/// The `execute_tool` wrapper a script that writes instance arrays gets first (43.00's
/// sandbox: imports only at top level, `execute_tool` is async).
pub const PREAMBLE_BODY: &str = r#"import json as _json

_ducky_orig_execute_tool = execute_tool

def _ducky_instance_array(key):
    return str(key).replace("_", "").lower() in ("perinstancesmdata", "perinstancesmcustomdata")

async def execute_tool(name, args=None, *a, **k):
    def _loads(v):
        if not isinstance(v, str):
            return v, False
        try:
            return _json.loads(v), True
        except Exception:
            return None, True
    parsed, encoded = _loads(args)
    if not isinstance(parsed, dict) or "setproperties" not in str(name).replace("_", "").lower():
        return await _ducky_orig_execute_tool(name, args, *a, **k)
    values, values_encoded = _loads(parsed.get("values"))
    if not isinstance(values, dict):
        return await _ducky_orig_execute_tool(name, args, *a, **k)
    keys = [key for key, val in values.items() if _ducky_instance_array(key) and isinstance(val, list) and val]
    if not keys:
        return await _ducky_orig_execute_tool(name, args, *a, **k)
    clear = dict(parsed)
    empty = {key: [] for key in keys}
    clear["values"] = _json.dumps(empty) if values_encoded else empty
    payload = _json.dumps(clear) if encoded else clear
    cleared = await _ducky_orig_execute_tool(name, payload, *a, **k)
    text = cleared if isinstance(cleared, str) else str(cleared)
    if "could not be set" in text or "ArrayAdd" in text:
        return cleared
    return await _ducky_orig_execute_tool(name, args, *a, **k)
"#;

/// The `call_tool` wrapper for UEFN 44's `execute_python` scripts (`_CALL_TOOL_PREAMBLE`).
pub const CALL_TOOL_PREAMBLE_BODY: &str = r#"import json as _json

_ducky_orig_call_tool = call_tool

def _ducky_instance_array(key):
    return str(key).replace("_", "").lower() in ("perinstancesmdata", "perinstancesmcustomdata")

async def call_tool(name, *a, **k):
    if "setproperties" not in str(name).replace("_", "").lower() or "values" not in k:
        return await _ducky_orig_call_tool(name, *a, **k)
    values = k["values"]
    encoded = isinstance(values, str)
    try:
        parsed = _json.loads(values) if encoded else values
    except Exception:
        parsed = None
    if not isinstance(parsed, dict):
        return await _ducky_orig_call_tool(name, *a, **k)
    keys = [key for key, val in parsed.items() if _ducky_instance_array(key) and isinstance(val, list) and val]
    if not keys:
        return await _ducky_orig_call_tool(name, *a, **k)
    empty = {key: [] for key in keys}
    await _ducky_orig_call_tool(name, *a, **{**k, "values": _json.dumps(empty) if encoded else empty})
    return await _ducky_orig_call_tool(name, *a, **k)
"#;

fn fold(text: &str) -> String {
    text.replace('_', "").to_lowercase()
}

fn is_instance_array_key(key: &str) -> bool {
    matches!(fold(key).as_str(), "perinstancesmdata" | "perinstancesmcustomdata")
}

/// `_loads_maybe`: (value, it was JSON text). Text that is not JSON is `None`.
fn loads_maybe(value: &Value) -> (Option<Value>, bool) {
    match value {
        Value::String(s) => (serde_json::from_str(s).ok(), true),
        other => (Some(other.clone()), false),
    }
}

fn encode(value: Value, encoded: bool) -> Value {
    if encoded {
        Value::String(dumps_ascii(&value))
    } else {
        value
    }
}

/// `guard_instance_array_script`: the wrapper first when a script writes instance arrays
/// (`call_tool`: 44's `execute_python`, else 43.x's `execute_tool_script`).
pub fn guard_instance_array_script(script: &str, call_tool: bool) -> String {
    if script.contains(MARKER) {
        return script.to_string();
    }
    let flat = fold(script);
    if !flat.contains("setproperties") || !flat.contains("perinstancesmdata") {
        return script.to_string();
    }
    format!("{MARKER}{}{script}", if call_tool { CALL_TOOL_PREAMBLE_BODY } else { PREAMBLE_BODY })
}

/// `_clear_values`: the values with each non-empty instance array as `[]`, or None.
fn clear_values(values: &Value) -> Option<Value> {
    let (obj, encoded) = loads_maybe(values);
    let obj = obj?;
    let obj = obj.as_object()?;
    let empty: Map<String, Value> = obj.iter().filter(|(k, v)| is_instance_array_key(k) && v.as_array().is_some_and(|a| !a.is_empty())).map(|(k, _)| (k.clone(), Value::Array(Vec::new()))).collect();
    if empty.is_empty() {
        return None;
    }
    Some(encode(Value::Object(empty), encoded))
}

/// `expand_epic_call`: one Epic `call_tool` as the calls Unreal accepts. A `SetProperties`
/// with a non-empty instance array becomes clear-then-set; an `ExecuteToolScript` that does
/// the same gets the wrapper first. The call goes out the way Epic takes it
/// ([`super::epic_catalog::normalize_call`]); names unchanged.
pub fn expand_epic_call(mcp_tool: &str, args: &Value) -> Vec<Value> {
    if mcp_tool != "call_tool" || !args.is_object() {
        return vec![args.clone()];
    }
    let renamed = super::epic_catalog::normalize_call(args);
    let args = &renamed;
    let tool = match &args["tool_name"] {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => crate::store::pyjson::pystr(other),
    };
    let leaf = fold(tool.rsplit('.').next().unwrap_or_default());
    let (inner, inner_encoded) = loads_maybe(args.get("arguments").unwrap_or(&Value::Null));
    let Some(inner) = inner.filter(Value::is_object) else { return vec![args.clone()] };
    if leaf == "executetoolscript" || leaf == "executepython" {
        let block = inner["script"].as_object().cloned(); // 43.00: {content, language}
        let source = match &block {
            Some(block) => block.get("content").and_then(Value::as_str),
            None => inner["script"].as_str(),
        };
        let Some(source) = source else { return vec![args.clone()] };
        let guarded = guard_instance_array_script(source, leaf == "executepython");
        if guarded == source {
            return vec![args.clone()];
        }
        let mut copied_inner = inner.clone();
        copied_inner["script"] = match block {
            Some(mut block) => {
                block.insert("content".into(), Value::String(guarded));
                Value::Object(block)
            }
            None => Value::String(guarded),
        };
        let mut copied = args.clone();
        copied["arguments"] = encode(copied_inner, inner_encoded);
        return vec![copied];
    }
    if leaf != "setproperties" {
        return vec![args.clone()];
    }
    let Some(cleared) = clear_values(inner.get("values").unwrap_or(&Value::Null)) else { return vec![args.clone()] };
    let mut next = inner.clone();
    next["values"] = cleared;
    let mut first = args.clone();
    first["arguments"] = encode(next, inner_encoded);
    vec![first, args.clone()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_instance_array_write_is_cleared_first() {
        let args = json!({"tool_name": "EditorToolset.SetProperties", "arguments": {"values": {"PerInstanceSMData": [{"a": 1}], "x": 2}}});
        let calls = expand_epic_call("call_tool", &args);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["arguments"]["values"], json!({"PerInstanceSMData": []}));
        // The write itself, in the shape 44.00 takes (toolset apart from the tool).
        assert_eq!(calls[1], json!({"tool_name": "SetProperties", "toolset_name": "EditorToolset", "arguments": args["arguments"]}));
        // JSON-text arguments go out as an object (44.00 refuses text); encoded values stay
        // encoded, as Python's json.dumps writes them.
        let encoded = json!({"tool_name": "set_properties", "arguments": "{\"values\": \"{\\\"perInstanceSMData\\\": [1]}\"}"});
        assert_eq!(expand_epic_call("call_tool", &encoded)[0]["arguments"], json!({"values": "{\"perInstanceSMData\": []}"}));
        assert_eq!(expand_epic_call("call_tool", &json!({"tool_name": "SetProperties", "arguments": {"values": {"PerInstanceSMData": []}}})).len(), 1);
        assert_eq!(expand_epic_call("list_toolsets", &args), vec![args.clone()]);
    }

    #[test]
    fn a_script_that_writes_instance_arrays_gets_the_wrapper_once() {
        let script = "await execute_tool('SetProperties', {'values': {'perInstanceSMData': [1]}})";
        let args = json!({"tool_name": "ExecuteToolScript", "arguments": {"script": {"content": script, "language": "python"}}});
        let out = expand_epic_call("call_tool", &args);
        let content = out[0]["arguments"]["script"]["content"].as_str().unwrap();
        assert!(content.starts_with(MARKER) && content.ends_with(script));
        assert_eq!(out[0]["arguments"]["script"]["language"], "python");
        assert_eq!(guard_instance_array_script(content, false), content);
        assert_eq!(guard_instance_array_script("print(1)", false), "print(1)");
    }
}
