//! `verse/verse_editable.py` and `verse/verse_focused.py`: the Verse @editable read and
//! wire tools. Every write goes through the wiring preflight (one compile + retry on stale
//! reflection); `get_verse_editables` clears the stale locks of fields it now sees hashed;
//! `inspect_verse_device` flags a pre-refactor listener.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::verse::wire_preflight::{note_resolved_fields, run_with_build_retry, Editor};
use crate::tools::Run;
use crate::tools_uefn::spec::{params, send, Arg, Simple, Ty, R, V};

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("get_verse_editables", (|a, w| Box::pin(wired(&GET_VERSE_EDITABLES, a, w))) as Run),
        ("set_verse_editable", |a, w| Box::pin(wired(&SET_VERSE_EDITABLE, a, w))),
        ("set_verse_texture_icon", |a, w| Box::pin(wired(&SET_VERSE_TEXTURE_ICON, a, w))),
        ("wire_verse_device_ref", |a, w| Box::pin(wired(&WIRE_VERSE_DEVICE_REF, a, w))),
        ("wire_verse_device_array", |a, w| Box::pin(wired(&WIRE_VERSE_DEVICE_ARRAY, a, w))),
        ("wire_verse_prop_assets", |a, w| Box::pin(wired(&WIRE_VERSE_PROP_ASSETS, a, w))),
        ("set_currency_config_entries", |a, w| Box::pin(wired(&SET_CURRENCY_CONFIG_ENTRIES, a, w))),
        ("inspect_verse_device", |a, w| Box::pin(wired(&INSPECT_VERSE_DEVICE, a, w))),
        ("resize_verse_array", |a, w| Box::pin(wired(&RESIZE_VERSE_ARRAY, a, w))),
        ("patch_verse_array_entry", |a, w| Box::pin(wired(&PATCH_VERSE_ARRAY_ENTRY, a, w))),
    ])
}

/// One tool: its args and sent params, how the params are reshaped, whether the send is
/// wrapped in the build retry (as which tool, on which field), and what is done to the answer.
struct Wire {
    row: Simple,
    /// The params after `row`: some tools build lists or pick one of two keys.
    shape: fn(Value) -> Result<Value, String>,
    /// `run_with_build_retry(tool_name=, field=)`: the field is a param key, or a literal
    /// field name when no param has that key ("CurrencyConfigs").
    retry: Option<(&'static str, &'static str)>,
    after: fn(&str, Value) -> Value,
}

const PRETTY: Arg = Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") };
const ACTOR_PATH: Arg = Arg { name: "actor_path", ty: Ty::Str, nullable: false, default: None };
const FIELD: Arg = Arg { name: "field", ty: Ty::Str, nullable: false, default: None };
const ARRAY_FIELD: Arg = Arg { name: "array_field", ty: Ty::Str, nullable: false, default: None };

fn same(sent: Value) -> Result<Value, String> {
    Ok(sent)
}

fn kept(_: &str, result: Value) -> Value {
    result
}

async fn wired(tool: &'static Wire, args: Value, identity: Value) -> Value {
    let out = async {
        let sent = (tool.shape)(params(&tool.row, &args)?)?;
        let actor_path = pystr(&sent["actor_path"]);
        let result = match tool.retry {
            None => send(&identity, tool.row.command, &sent, tool.row.timeout).await?,
            Some((tool_name, field_key)) => {
                let field = sent.get(field_key).map(pystr).unwrap_or_else(|| field_key.to_string());
                let (identity, command, sent) = (&identity, tool.row.command, &sent);
                let host = Editor::new(identity);
                run_with_build_retry(&host, move || send(identity, command, sent, None), tool_name, &actor_path, &field).await?
            }
        };
        Ok(tool_json(&(tool.after)(&actor_path, result), arg_bool(&args, "pretty")))
    };
    answer(tool.row.name, out.await)
}

static GET_VERSE_EDITABLES: Wire = Wire {
    row: Simple {
        name: "get_verse_editables",
        command: "get_verse_editables",
        timeout: None,
        args: &[ACTOR_PATH, Arg { name: "include_wiring_hints", ty: Ty::Bool, nullable: false, default: Some("true") }, PRETTY],
        params: &[("actor_path", V::Arg("actor_path"), R::Always), ("include_wiring_hints", V::Arg("include_wiring_hints"), R::Always)],
    },
    shape: same,
    retry: None,
    after: note_hashed,
};

/// The editables that now carry a `mangled_name` (the result may be a JSON string).
fn hashed_fields(result: &Value) -> Vec<String> {
    let parsed;
    let payload = match result {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).unwrap_or(Value::Null);
            &parsed
        }
        other => other,
    };
    let editables = payload.get("editables").and_then(Value::as_object).into_iter().flatten();
    editables.filter(|(_, info)| truthy(&info["mangled_name"])).map(|(name, _)| name.clone()).collect()
}

fn note_hashed(actor_path: &str, result: Value) -> Value {
    let hashed = hashed_fields(&result);
    if !hashed.is_empty() {
        note_resolved_fields(actor_path, &hashed.iter().map(String::as_str).collect::<Vec<_>>());
    }
    result
}

static INSPECT_VERSE_DEVICE: Wire = Wire {
    row: Simple {
        name: "inspect_verse_device",
        command: "get_verse_editables",
        timeout: None,
        args: &[ACTOR_PATH, PRETTY],
        params: &[("actor_path", V::Arg("actor_path"), R::Always), ("include_wiring_hints", V::Lit("false"), R::Always)],
    },
    shape: same,
    retry: None,
    after: annotate_stale_listener,
};

/// `_annotate_stale_listener`: a pre-refactor listener answers without `verse_source_mode`
/// and STOPs with `no_verse_source` though the Verse is compiled.
fn annotate_stale_listener(_: &str, mut result: Value) -> Value {
    if let Value::Object(map) = &mut result {
        let old = map.get("verse_source_mode").is_none_or(Value::is_null);
        let stopped = map.get("STOP").is_some_and(truthy) && map.get("wiring").and_then(|w| w.get("status")) == Some(&json!("no_verse_source"));
        if old && stopped {
            map.insert(
                "diagnostics".into(),
                json!({"stale_listener": true, "message": "UEFN is running an outdated MCP listener (missing verse_source_mode / script-hash fallback). Verse is likely compiled — the tool code is stale. Fix: keep UEFN-Ducky.exe running, call reload_listener once; if still stuck, stay on workspace_*. Never restart UEFN."}),
            );
        }
    }
    result
}

static SET_VERSE_EDITABLE: Wire = Wire {
    row: Simple {
        name: "set_verse_editable",
        command: "set_verse_editable",
        timeout: None,
        args: &[
            ACTOR_PATH,
            FIELD,
            Arg { name: "target_path", ty: Ty::Str, nullable: false, default: Some("\"\"") },
            Arg { name: "value", ty: Ty::Any, nullable: true, default: Some("null") },
            PRETTY,
        ],
        params: &[
            ("actor_path", V::Arg("actor_path"), R::Always),
            ("field", V::Arg("field"), R::Always),
            ("target_path", V::Arg("target_path"), R::IfTruthy),
            ("value", V::Arg("value"), R::IfNotNone),
        ],
    },
    shape: same,
    retry: Some(("set_verse_editable", "field")),
    after: kept,
};

static SET_VERSE_TEXTURE_ICON: Wire = Wire {
    row: Simple {
        name: "set_verse_texture_icon",
        command: "set_verse_texture_icon",
        timeout: None,
        args: &[
            ACTOR_PATH,
            Arg { name: "icon_field", ty: Ty::Str, nullable: false, default: None },
            Arg { name: "texture_path", ty: Ty::Str, nullable: false, default: None },
            Arg { name: "array_field", ty: Ty::Str, nullable: false, default: Some("\"\"") },
            Arg { name: "entry_index", ty: Ty::Int, nullable: false, default: Some("0") },
            PRETTY,
        ],
        params: &[
            ("actor_path", V::Arg("actor_path"), R::Always),
            ("icon_field", V::Arg("icon_field"), R::Always),
            ("texture_path", V::Arg("texture_path"), R::Always),
            ("array_field", V::Arg("array_field"), R::Always),
            ("entry_index", V::Arg("entry_index"), R::Always),
        ],
    },
    shape: same,
    retry: Some(("set_verse_texture_icon", "icon_field")),
    after: kept,
};

static WIRE_VERSE_DEVICE_REF: Wire = Wire {
    row: Simple {
        name: "wire_verse_device_ref",
        command: "wire_verse_device_ref",
        timeout: None,
        args: &[ACTOR_PATH, FIELD, Arg { name: "target_path", ty: Ty::Str, nullable: false, default: None }, PRETTY],
        params: &[
            ("actor_path", V::Arg("actor_path"), R::Always),
            ("field", V::Arg("field"), R::Always),
            ("target_path", V::Arg("target_path"), R::Always),
        ],
    },
    shape: same,
    retry: Some(("wire_verse_device_ref", "field")),
    after: kept,
};

static WIRE_VERSE_DEVICE_ARRAY: Wire = Wire {
    row: Simple {
        name: "wire_verse_device_array",
        command: "wire_verse_device_array",
        timeout: None,
        args: &[
            ACTOR_PATH,
            FIELD,
            Arg { name: "target_path", ty: Ty::Str, nullable: false, default: Some("\"\"") },
            Arg { name: "target_paths", ty: Ty::ListStr, nullable: true, default: Some("null") },
            Arg { name: "replace", ty: Ty::Bool, nullable: false, default: Some("false") },
            PRETTY,
        ],
        params: &[
            ("actor_path", V::Arg("actor_path"), R::Always),
            ("field", V::Arg("field"), R::Always),
            ("target_path", V::Arg("target_path"), R::Always),
            ("target_paths", V::Arg("target_paths"), R::Always),
            ("replace", V::Arg("replace"), R::Always),
        ],
    },
    shape: device_array,
    retry: Some(("wire_verse_device_array", "field")),
    after: kept,
};

/// One `target_path` wins over `target_paths`; no targets is only a clear (`replace`).
fn device_array(sent: Value) -> Result<Value, String> {
    let paths = if truthy(&sent["target_path"]) { json!([sent["target_path"]]) } else { sent["target_paths"].as_array().map_or(json!([]), |p| json!(p)) };
    let replace = sent["replace"] == true;
    if paths.as_array().is_some_and(Vec::is_empty) && !replace {
        return Err("wire_verse_device_array needs at least one target: pass target_path or target_paths=[...]. To clear the list, pass replace=True with no targets. For scalar spawners (NPCSpawner1, NPCSpawner2, …) use wire_verse_device_ref.".into());
    }
    Ok(json!({"actor_path": sent["actor_path"], "field": sent["field"], "target_paths": paths, "replace": replace}))
}

static WIRE_VERSE_PROP_ASSETS: Wire = Wire {
    row: Simple {
        name: "wire_verse_prop_assets",
        command: "wire_verse_prop_assets",
        timeout: None,
        args: &[ACTOR_PATH, FIELD, Arg { name: "asset_path", ty: Ty::Str, nullable: false, default: None }, PRETTY],
        params: &[
            ("actor_path", V::Arg("actor_path"), R::Always),
            ("field", V::Arg("field"), R::Always),
            ("asset_path", V::Arg("asset_path"), R::Always),
        ],
    },
    shape: |sent| Ok(json!({"actor_path": sent["actor_path"], "field": sent["field"], "asset_paths": [sent["asset_path"]]})),
    retry: None,
    after: kept,
};

static SET_CURRENCY_CONFIG_ENTRIES: Wire = Wire {
    row: Simple {
        name: "set_currency_config_entries",
        command: "set_currency_config_entries",
        timeout: None,
        args: &[
            ACTOR_PATH,
            Arg { name: "entries", ty: Ty::Any, nullable: true, default: Some("null") },
            Arg { name: "count", ty: Ty::Int, nullable: false, default: Some("0") },
            PRETTY,
        ],
        params: &[
            ("actor_path", V::Arg("actor_path"), R::Always),
            ("entries", V::Arg("entries"), R::Always),
            ("count", V::Arg("count"), R::Always),
        ],
    },
    // Rows given win; else that many empty rows.
    shape: |sent| {
        Ok(match sent["entries"].is_null() {
            false => json!({"actor_path": sent["actor_path"], "entries": sent["entries"]}),
            true => json!({"actor_path": sent["actor_path"], "count": sent["count"]}),
        })
    },
    retry: Some(("set_currency_config_entries", "CurrencyConfigs")),
    after: kept,
};

static RESIZE_VERSE_ARRAY: Wire = Wire {
    row: Simple {
        name: "resize_verse_array",
        command: "resize_verse_array_field",
        timeout: None,
        args: &[ACTOR_PATH, ARRAY_FIELD, Arg { name: "count", ty: Ty::Int, nullable: false, default: None }, PRETTY],
        params: &[
            ("actor_path", V::Arg("actor_path"), R::Always),
            ("array_field", V::Arg("array_field"), R::Always),
            ("count", V::Arg("count"), R::Always),
        ],
    },
    shape: same,
    retry: Some(("resize_verse_array_field", "array_field")),
    after: kept,
};

static PATCH_VERSE_ARRAY_ENTRY: Wire = Wire {
    row: Simple {
        name: "patch_verse_array_entry",
        command: "patch_verse_array_entry",
        timeout: None,
        args: &[
            ACTOR_PATH,
            ARRAY_FIELD,
            Arg { name: "index", ty: Ty::Int, nullable: false, default: None },
            Arg { name: "properties", ty: Ty::Any, nullable: false, default: None },
            PRETTY,
        ],
        params: &[
            ("actor_path", V::Arg("actor_path"), R::Always),
            ("array_field", V::Arg("array_field"), R::Always),
            ("index", V::Arg("index"), R::Always),
            ("properties", V::Arg("properties"), R::Always),
        ],
    },
    shape: same,
    retry: Some(("patch_verse_array_entry", "array_field")),
    after: kept,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_targets_pick_one_or_the_list() {
        let sent = json!({"actor_path": "D", "field": "Props", "target_path": "P0", "target_paths": ["P1"], "replace": false});
        assert_eq!(device_array(sent).unwrap()["target_paths"], json!(["P0"]));
        let sent = json!({"actor_path": "D", "field": "Props", "target_path": "", "target_paths": null, "replace": true});
        assert_eq!(device_array(sent).unwrap()["target_paths"], json!([]));
        let sent = json!({"actor_path": "D", "field": "Props", "target_path": "", "target_paths": [], "replace": false});
        assert!(device_array(sent).unwrap_err().starts_with("wire_verse_device_array needs at least one target"));
    }

    #[test]
    fn hashed_fields_read_a_json_string_too() {
        let result = json!({"editables": {"A": {"mangled_name": "__verse_0x1_A"}, "B": {"mangled_name": ""}, "C": 3}});
        assert_eq!(hashed_fields(&result), vec!["A".to_string()]);
        assert_eq!(hashed_fields(&Value::String(result.to_string())), vec!["A".to_string()]);
        assert!(hashed_fields(&json!("not json")).is_empty());
    }

    #[test]
    fn only_an_old_listener_gets_the_diagnostic() {
        let old = json!({"STOP": true, "wiring": {"status": "no_verse_source"}});
        assert_eq!(annotate_stale_listener("", old)["diagnostics"]["stale_listener"], true);
        let new = json!({"STOP": true, "verse_source_mode": "script", "wiring": {"status": "no_verse_source"}});
        assert!(annotate_stale_listener("", new).get("diagnostics").is_none());
    }
}
