//! `scene/scene_graph.py`'s `instantiate_prefab`: the translation is turned into SpatialMath
//! `[forward, left, up]` before the send, and a bad one is answered, never sent.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::Run;
use crate::tools_uefn::spec::{params, send, Arg, Simple, Ty, R, V};

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([("instantiate_prefab", (|a, w| Box::pin(instantiate_prefab(a, w))) as Run)])
}

static INSTANTIATE_PREFAB: Simple = Simple {
    name: "instantiate_prefab",
    command: "instantiate_prefab",
    timeout: None,
    args: &[
        Arg { name: "prefab_path", ty: Ty::Str, nullable: false, default: None },
        Arg { name: "name", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "parent_entity", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "translation", ty: Ty::Any, nullable: true, default: Some("null") },
        Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") },
    ],
    params: &[
        ("prefab_path", V::Arg("prefab_path"), R::Always),
        ("name", V::Arg("name"), R::Always),
        ("parent_entity", V::Arg("parent_entity"), R::Always),
    ],
};

fn number(value: &Value) -> Result<f64, String> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .ok_or_else(|| "translation takes three numbers: [forward, left, up].".to_string())
}

/// `spatial_translation`: `[forward, left, up]` from that list, `{forward, left, up}`, or
/// Unreal `{x, y, z}` (Y is right in Unreal, so left = -y).
pub fn spatial_translation(value: &Value) -> Result<Vec<f64>, String> {
    if let Value::Object(map) = value {
        let given: HashMap<String, &Value> = map.iter().map(|(k, v)| (k.to_lowercase(), v)).collect();
        let pick = |keys: [&str; 3]| keys.iter().map(|k| given.get(*k).copied()).collect::<Option<Vec<_>>>();
        if let Some([f, l, u]) = pick(["forward", "left", "up"]).as_deref() {
            return Ok(vec![number(f)?, number(l)?, number(u)?]);
        }
        if let Some([x, y, z]) = pick(["x", "y", "z"]).as_deref() {
            return Ok(vec![number(x)?, -number(y)?, number(z)?]);
        }
        return Err("translation takes [forward, left, up], {forward, left, up} or Unreal {x, y, z}.".into());
    }
    match value.as_array() {
        Some(items) if items.len() == 3 => items.iter().map(number).collect(),
        _ => Err("translation takes three numbers: [forward, left, up].".into()),
    }
}

async fn instantiate_prefab(args: Value, identity: Value) -> Value {
    let row = &INSTANTIATE_PREFAB;
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let mut sent = params(row, &args)?;
        let translation = args.get("translation").unwrap_or(&Value::Null);
        if !translation.is_null() {
            match spatial_translation(translation) {
                Ok(t) => sent["translation"] = json!(t),
                Err(error) => return Ok(tool_json(&json!({"ok": false, "error": error}), pretty)),
            }
        }
        Ok(tool_json(&send(&identity, row.command, &sent, row.timeout).await?, pretty))
    };
    answer(row.name, out.await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_translation_shape_is_forward_left_up() {
        assert_eq!(spatial_translation(&json!([1, 2, 3])).unwrap(), vec![1.0, 2.0, 3.0]);
        assert_eq!(spatial_translation(&json!({"Forward": 1, "left": 2, "UP": 3})).unwrap(), vec![1.0, 2.0, 3.0]);
        assert_eq!(spatial_translation(&json!({"x": 1, "y": 2, "z": 3})).unwrap(), vec![1.0, -2.0, 3.0]);
        assert!(spatial_translation(&json!([1, 2])).unwrap_err().contains("three numbers"));
        assert!(spatial_translation(&json!({"a": 1})).unwrap_err().contains("Unreal {x, y, z}"));
    }
}
