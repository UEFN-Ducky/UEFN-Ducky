//! An island's Beta Access flags from its `*.uefnproject` (`frontend/uefn_project_beta.py`),
//! read from disk, so no editor needs to be open.
#![allow(clippy::disallowed_methods)] // callers run it on a blocking thread

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

/// `Path(raw)` as Python prints it: Windows separators, no trailing one.
fn py_path(raw: &str) -> PathBuf {
    let mut text = if cfg!(windows) { raw.replace('/', "\\") } else { raw.to_string() };
    while text.len() > 1 && text.ends_with(std::path::MAIN_SEPARATOR) && !text.ends_with(":\\") {
        text.pop();
    }
    PathBuf::from(text)
}

/// `sorted(root.glob("*.uefnproject"))[0]`. Windows globs ignore case.
fn uefnproject(root: &Path) -> Option<PathBuf> {
    let matches = |name: &str| if cfg!(windows) { name.to_lowercase().ends_with(".uefnproject") } else { name.ends_with(".uefnproject") };
    let mut found: Vec<PathBuf> = std::fs::read_dir(root).ok()?.flatten().filter(|e| matches(&e.file_name().to_string_lossy())).map(|e| e.path()).collect();
    found.sort();
    found.into_iter().next()
}

/// `read_uefn_beta_access(project_root)`.
pub fn read(project_root: &str) -> Value {
    let mut out = json!({
        "ok": false, "python_editor_scripting": false, "uefn_mcp_toolsets": false, "scene_graph": false,
        "python_and_toolsets": false, "listener_init_race": false, "agent_note": "", "project_file": "",
    });
    let raw = project_root.trim();
    if raw.is_empty() {
        out["agent_note"] = "No panel project selected — cannot read Beta Access flags.".into();
        return out;
    }
    let root = py_path(raw);
    let Some(path) = uefnproject(&root).filter(|p| p.is_file()) else {
        out["agent_note"] = format!("No .uefnproject under {}", root.display()).into();
        return out;
    };
    let Some(data) = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) else {
        out["agent_note"] = format!("Could not parse {}", path.file_name().unwrap_or_default().to_string_lossy()).into();
        return out;
    };
    let empty = Map::new();
    let obj = |v: Option<&Value>| v.and_then(Value::as_object).cloned().unwrap_or_else(|| empty.clone());
    let Value::Object(data) = data else { return out };
    let experimental = obj(obj(data.get("dataSets")).get("experimental"));
    let on = |section: &str, flag: &str| obj(experimental.get(section)).get(flag) == Some(&Value::Bool(true));
    let py = on("pythonExperimental", "bEnablePythonForProject");
    let toolsets = on("toolsets", "bEnableToolsetsForProject");
    let both = py && toolsets;
    let note = if both {
        "Restart UEFN once if the Ducky listener stays offline after an update. Ducky :4200 and UEFN MCP :8000 are meant to run together."
    } else if toolsets {
        "UEFN MCP Toolsets on without Python — enable Python Editor Scripting for the Ducky listener."
    } else if py {
        "Python on without UEFN MCP Toolsets — enable Toolsets for nested unreal__* tools."
    } else {
        ""
    };
    json!({
        "ok": true, "python_editor_scripting": py, "uefn_mcp_toolsets": toolsets,
        "scene_graph": on("sceneGraph", "bIsSceneGraphSystemAllowed"), "python_and_toolsets": both,
        // A risk flag only: the bridge status clears it while the listener is online.
        "listener_init_race": both, "agent_note": note, "project_file": path.display().to_string(),
    })
}
