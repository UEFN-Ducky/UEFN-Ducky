//! The image and 3D steps (`automations/media.py`): each node type has a table of
//! backends (a plugin's tool: Meshy, 3D AI Studio, the image tools plugins declare, or an AI
//! gateway plugin's own image node); the step calls the one picked in its details and turns
//! the files it downloads into file refs. Plus Send to UEFN and the Blender steps.
//!
//! Paid backends keep the plugins' spend lock: a step only spends when its "Spend credits"
//! switch is on, or a person pressed play on this run.
//! ponytail: "ready" means the backend's plugin is turned on here (a gateway's key is the
//! gateway's own check when it runs).

#![allow(clippy::disallowed_methods)] // every file read here runs on the run's blocking thread

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use super::super::catalog::{self, Plugins};
use super::super::expr::{as_number, Num};
use super::super::graph::text;
use super::super::nodes::files::{file_ref, kind_of, path_of, with_url};
use super::super::services;
use super::{Fields, Runner};
use crate::store::pyjson::{pystr, truthy};

const MESHY: &str = "Meshy";
const STUDIO: &str = "3D AI Studio";
const AUTO: &str = "auto";
const MAX_INLINE_MODEL: usize = 25 * 1024 * 1024;
const TOOL_LIMIT: Duration = Duration::from_secs(1800);
/// plugin id → (backend id, label, model, name) of the gateways whose image node we know.
/// OpenAI retired gpt-image-1 ("does not exist", Dec 10 2026).
const GATEWAY_IMAGES: [(&str, &str, &str, &str); 2] = [("google", "google_imagen", "imagen-4.0-generate-001", "Google"), ("openai", "openai_image", "gpt-image-2", "OpenAI")];

/// node type → (output pin, file kind).
pub const OUTPUT: [(&str, &str); 16] = [
    ("image.generate", "image"), ("image.edit", "image"), ("image.remove_bg", "image"), ("image.upscale", "image"),
    ("mesh.generate", "mesh"), ("mesh.from_image", "mesh"), ("mesh.remesh", "mesh"), ("mesh.retexture", "mesh"),
    ("mesh.rig", "mesh"), ("mesh.animate", "mesh"), ("mesh.multi_view", "mesh"), ("mesh.uv_unwrap", "mesh"),
    ("mesh.convert", "mesh"), ("mesh.render", "image"), ("mesh.repair", "mesh"), ("mesh.bake", "mesh"),
];

type Built = fn(&Fields, &Fields) -> Result<Fields, String>;

#[derive(Clone)]
enum Args {
    Builtin(Built),
    /// A plugin's declared image tool (its row from `automations_image_generators`).
    Declared(Value),
    /// A gateway plugin's image node (edit: the picture goes in too).
    Gateway(bool),
    /// A plugin's backend for a built-in node (its row from `automations_media_backends`).
    Media(Value),
}

#[derive(Clone)]
struct Backend {
    id: String,
    label: String,
    plugin: String,
    plugin_id: String,
    tool: String,
    node: String,
    model: String,
    credits: i64,
    cost: String,
    paid: bool,
    stage: String,
    declared: bool,
    fields: Vec<Value>,
    args: Args,
}

fn row(plugin: &str, pid: &str, tool: &str, label: &str, credits: i64, args: Built, id: &str, stage: &str) -> Backend {
    let id = if !id.is_empty() { id.to_string() } else if pid == "meshy" { tool.to_string() } else { tool.trim_start_matches("studio3d_image_").trim_start_matches("studio3d_").to_string() };
    Backend { id, label: label.into(), plugin: plugin.into(), plugin_id: pid.into(), tool: tool.into(), node: String::new(), model: String::new(), credits, cost: String::new(), paid: false, stage: stage.into(), declared: false, fields: Vec::new(), args: Args::Builtin(args) }
}

fn meshy(tool: &str, label: &str, credits: i64, args: Built) -> Backend {
    row(MESHY, "meshy", tool, label, credits, args, "", "")
}

fn studio(tool: &str, label: &str, credits: i64, args: Built, id: &str) -> Backend {
    row(STUDIO, "studio3d", tool, label, credits, args, id, "")
}

/// `BACKENDS`: node type → its built-in backends (first = default).
fn builtin(ntype: &str) -> Option<Vec<Backend>> {
    Some(match ntype {
        "image.generate" => Vec::new(),
        "image.edit" => vec![meshy("meshy_image_to_image", "Meshy · Nano Banana", 5, |i, c| image_and_prompt(i, c).map(|mut a| {
            a.insert("ai_model".into(), json!("nano-banana"));
            a
        }))],
        "image.remove_bg" => vec![studio("studio3d_remove_bg", STUDIO, 5, image, "studio3d")],
        "image.upscale" => vec![studio("studio3d_image_enhance", STUDIO, 20, image, "studio3d")],
        "mesh.generate" => vec![
            meshy("meshy_text_to_3d", MESHY, 25, prompt),
            studio("studio3d_tripo", "Tripo v3", 60, prompt, ""),
            studio("studio3d_tencent_rapid", "Hunyuan Rapid", 35, prompt, ""),
            studio("studio3d_tencent_pro", "Hunyuan Pro", 80, prompt, ""),
            studio("studio3d_tripo_p1", "Tripo P1", 100, prompt, ""),
        ],
        "mesh.from_image" => vec![
            meshy("meshy_image_to_3d", MESHY, 25, meshy_from_image),
            studio("studio3d_trellis", "TRELLIS.2", 30, image, ""),
            studio("studio3d_tripo", "Tripo v3", 60, image, ""),
            studio("studio3d_tencent_rapid", "Hunyuan Rapid", 35, image, ""),
            studio("studio3d_tencent_pro", "Hunyuan Pro", 80, image, ""),
        ],
        "mesh.multi_view" => vec![meshy("meshy_multi_image_to_3d", MESHY, 25, multi_view)],
        "mesh.remesh" => vec![meshy("meshy_remesh", "Meshy remesh", 5, remesh), studio("studio3d_optimize", "3D AI Studio optimize", 10, studio_model, "studio3d_optimize")],
        "mesh.uv_unwrap" => vec![meshy("meshy_uv_unwrap", MESHY, 5, |i, _| model_source(i))],
        "mesh.convert" => vec![meshy("meshy_convert", MESHY, 1, convert_meshy), studio("studio3d_convert", STUDIO, 10, convert_studio, "studio3d_convert")],
        "mesh.render" => vec![studio("studio3d_render", STUDIO, 15, studio_model, "studio3d")],
        "mesh.repair" => vec![studio("studio3d_repair", STUDIO, 75, studio_model, "studio3d")],
        "mesh.bake" => vec![studio("studio3d_bake_texture", STUDIO, 5, bake, "studio3d")],
        "mesh.retexture" => vec![meshy("meshy_retexture", MESHY, 10, retexture)],
        "mesh.rig" => vec![row(MESHY, "meshy", "meshy_rig", MESHY, 5, rig, "", "rig")],
        "mesh.animate" => vec![row(MESHY, "meshy", "meshy_animate", MESHY, 3, animate, "", "animate")],
        _ => return None,
    })
}

pub fn is_media(ntype: &str) -> bool {
    builtin(ntype).is_some()
}

// --------------------------------------------------------------------------- inputs

fn is_remote(path: &str) -> bool {
    let low = path.to_lowercase();
    low.starts_with("http://") || low.starts_with("https://") || low.starts_with("data:")
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string())
}

fn need_file(inputs: &Fields, pin: &str, what: &str) -> Result<String, String> {
    let path = path_of(inputs.get(pin).unwrap_or(&Value::Null));
    if path.is_empty() {
        return Err(format!("Nothing in {what}: wire one in or pick it in the details."));
    }
    if !is_remote(&path) && !Path::new(&path).is_file() {
        return Err(format!("{what} {} isn't on this PC any more.", file_name(&path)));
    }
    Ok(path)
}

fn need_text(inputs: &Fields, pin: &str, what: &str) -> Result<String, String> {
    let said = match inputs.get(pin) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(v @ (Value::Object(_) | Value::Array(_))) => crate::store::pyjson::dumps(v),
        Some(Value::Null) | None => String::new(),
        Some(v) => pystr(v).trim().to_string(),
    };
    if said.is_empty() {
        return Err(format!("Nothing in {what}: wire text in or type it in the details."));
    }
    Ok(said)
}

fn number(inputs: &Fields, cfg: &Fields, key: &str, default: f64) -> f64 {
    for raw in [inputs.get(key), cfg.get(key)].into_iter().flatten() {
        if raw.is_null() || raw == "" {
            continue;
        }
        match as_number(raw) {
            Num::F(f) if f.is_nan() => continue,
            n => return n.f(),
        }
    }
    default
}

fn hint(inputs: &Fields) -> Option<String> {
    inputs.get("prompt").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()).map(String::from)
}

fn one(key: &str, value: impl Into<Value>) -> Fields {
    [(key.to_string(), value.into())].into_iter().collect()
}

/// How a Meshy edit finds the model: the Meshy task that made it, its link, else the file inline.
fn model_source(inputs: &Fields) -> Result<Fields, String> {
    let r = inputs.get("mesh").cloned().unwrap_or(Value::Null);
    if text(r.get("provider")) == MESHY && r.get("task_id").is_some_and(truthy) {
        return Ok(one("input_task_id", pystr(&r["task_id"])));
    }
    if text(r.get("remote")).starts_with("https://") {
        return Ok(one("model_url", text(r.get("remote"))));
    }
    let path = need_file(inputs, "mesh", "3D model")?;
    if is_remote(&path) {
        return Ok(one("model_url", path));
    }
    let data = std::fs::read(&path).map_err(|e| e.to_string())?;
    if data.len() > MAX_INLINE_MODEL {
        return Err(format!("{} is over 25 MB; Meshy can only edit models it made or smaller files.", file_name(&path)));
    }
    use base64::Engine;
    Ok(one("model_url", format!("data:application/octet-stream;base64,{}", base64::engine::general_purpose::STANDARD.encode(data))))
}

fn prompt(inputs: &Fields, _: &Fields) -> Result<Fields, String> {
    Ok(one("prompt", need_text(inputs, "prompt", "Prompt")?))
}

fn image(inputs: &Fields, _: &Fields) -> Result<Fields, String> {
    Ok(one("image", need_file(inputs, "image", "Image")?))
}

fn image_and_prompt(inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    let mut out = image(inputs, cfg)?;
    out.insert("prompt".into(), json!(need_text(inputs, "prompt", "Prompt")?));
    Ok(out)
}

fn meshy_from_image(inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    let mut out = image(inputs, cfg)?;
    if let Some(h) = hint(inputs) {
        out.insert("texture_prompt".into(), json!(h));
    }
    Ok(out)
}

fn remesh(inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    let mut out = model_source(inputs)?;
    out.insert("target_polycount".into(), json!(number(inputs, cfg, "polycount", 30000.0) as i64));
    out.insert("topology".into(), json!(if text(cfg.get("topology")) == "quad" { "quad" } else { "triangle" }));
    Ok(out)
}

fn retexture(inputs: &Fields, _: &Fields) -> Result<Fields, String> {
    let style = path_of(inputs.get("style_image").unwrap_or(&Value::Null));
    let h = hint(inputs);
    if style.is_empty() && h.is_none() {
        return Err("Nothing in Style: type a style prompt or wire a style picture in.".into());
    }
    let mut out = model_source(inputs)?;
    if let Some(h) = h {
        out.insert("text_style_prompt".into(), json!(h));
    }
    if !style.is_empty() {
        out.insert("image_style".into(), json!(need_file(inputs, "style_image", "Style image")?));
    }
    Ok(out)
}

fn rig(inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    let mut out = model_source(inputs)?;
    out.insert("height_meters".into(), json!(number(inputs, cfg, "height", 1.7)));
    Ok(out)
}

fn words(raw: &Value) -> Vec<Value> {
    match raw {
        Value::Array(items) => items.clone(),
        other => pystr(other).replace(',', " ").split_whitespace().map(|w| json!(w)).collect(),
    }
}

fn actions_raw<'a>(inputs: &'a Fields, cfg: &'a Fields, also: &str) -> Value {
    match inputs.get("actions") {
        Some(v) if !v.is_null() && v != "" && v != &json!([]) => v.clone(),
        _ => cfg.get("actions").filter(|v| !v.is_null() && *v != "").or_else(|| cfg.get(also)).cloned().unwrap_or(Value::Null),
    }
}

/// `action_ids`: '12, 35 101' or a list → [12, 35, 101] (at most 10).
pub fn action_ids(inputs: &Fields, cfg: &Fields) -> Result<Vec<i64>, String> {
    let mut out: Vec<i64> = Vec::new();
    for item in words(&actions_raw(inputs, cfg, "action_id")) {
        let value = match as_number(&item) {
            Num::F(f) if !f.is_finite() => return Err(format!("Animations are numbers from the Meshy library, not {}.", crate::store::pyjson::repr(&item))),
            n => n.f() as i64,
        };
        if matches!(&item, Value::String(s) if s.trim().parse::<f64>().is_err()) {
            return Err(format!("Animations are numbers from the Meshy library, not {}.", crate::store::pyjson::repr(&item)));
        }
        if value <= 0 {
            return Err("Walking and running come with the Rig node; animations here are numbers from 1 up (Idle 1 is 11).".into());
        }
        if !out.contains(&value) {
            out.push(value);
        }
    }
    if out.is_empty() {
        return Err("Set the animation numbers in the details (the Meshy animation library lists them).".into());
    }
    if out.len() > 10 {
        return Err("Ten animations at most per node.".into());
    }
    Ok(out)
}

/// `action_names`: a plugin backend's animations by name (at most 10).
fn action_names(inputs: &Fields, cfg: &Fields) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for item in words(&actions_raw(inputs, cfg, "actions")) {
        let name = pystr(&item).trim().to_string();
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    if out.is_empty() {
        return Err("Set the animations in the details (names from the backend's library, like idle, walk, run).".into());
    }
    if out.len() > 10 {
        return Err("Ten animations at most per node.".into());
    }
    Ok(out)
}

fn animate(inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    let r = inputs.get("mesh").cloned().unwrap_or(Value::Null);
    if !(text(r.get("provider")) == MESHY && text(r.get("stage")) == "rig" && r.get("task_id").is_some_and(truthy)) {
        return Err("Animate needs the model straight from a Rig node (Meshy).".into());
    }
    let mut out = one("rig_task_id", pystr(&r["task_id"]));
    out.insert("action_id".into(), json!(action_ids(inputs, cfg)?[0]));
    Ok(out)
}

/// A web link to the model: 3D AI Studio's tools only take links.
fn web_link(inputs: &Fields, pin: &str, what: &str) -> Result<String, String> {
    let r = inputs.get(pin).cloned().unwrap_or(Value::Null);
    if text(r.get("remote")).starts_with("https://") {
        return Ok(text(r.get("remote")));
    }
    let path = path_of(&r);
    if path.to_lowercase().starts_with("https://") {
        return Ok(path);
    }
    if path.is_empty() {
        return Err(format!("Nothing in {what}: wire a model in."));
    }
    Err(format!("3D AI Studio needs a model one of the 3D generators made (it has a web link); {} is only on this PC. Use the Meshy backend for local files.", file_name(&path)))
}

fn studio_model(inputs: &Fields, _: &Fields) -> Result<Fields, String> {
    Ok(one("model_url", web_link(inputs, "mesh", "3D model")?))
}

fn multi_view(inputs: &Fields, _: &Fields) -> Result<Fields, String> {
    let raw = inputs.get("images").cloned().unwrap_or(Value::Null);
    let items = if let Value::Array(items) = raw { items } else { vec![raw] };
    let paths: Vec<String> = items.iter().map(path_of).filter(|p| !p.is_empty()).collect();
    if paths.len() < 2 {
        return Err("Multi-view needs at least 2 pictures of the same thing (front, side, back…).".into());
    }
    for path in &paths {
        if !path.to_lowercase().starts_with("http") && !Path::new(path).is_file() {
            return Err(format!("{} isn't on this PC any more.", file_name(path)));
        }
    }
    Ok(one("images", crate::store::pyjson::dumps(&json!(paths.iter().take(4).collect::<Vec<_>>()))))
}

fn format(cfg: &Fields, allowed: &[&str]) -> Result<String, String> {
    let fmt = Some(text(cfg.get("format")).trim().to_lowercase()).filter(|f| !f.is_empty()).unwrap_or_else(|| "fbx".into());
    if !allowed.contains(&fmt.as_str()) {
        return Err(format!("This backend makes {}; pick one of those or another backend.", allowed.join(", ")));
    }
    Ok(fmt)
}

fn convert_meshy(inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    let mut out = model_source(inputs)?;
    out.insert("target_formats".into(), json!(format(cfg, &["fbx", "glb", "obj", "usdz", "stl"])?));
    Ok(out)
}

fn convert_studio(inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    let mut out = one("model_url", web_link(inputs, "mesh", "3D model")?);
    out.insert("output_format".into(), json!(format(cfg, &["fbx", "obj", "stl", "ply"])?));
    Ok(out)
}

fn bake(inputs: &Fields, _: &Fields) -> Result<Fields, String> {
    let mut out = one("high_poly_url", web_link(inputs, "high", "High-poly model")?);
    out.insert("low_poly_url".into(), json!(web_link(inputs, "low", "Low-poly model")?));
    Ok(out)
}

/// The settings the person set for this backend in the node's details (its own fields only).
fn chosen(cfg: &Fields, id: &str, fields: &[Value]) -> Fields {
    let allowed: Vec<String> = fields.iter().map(|f| text(f.get("id"))).collect();
    let settings = cfg.get("gateway_config").and_then(|g| g.get(id)).and_then(Value::as_object).cloned().unwrap_or_default();
    settings.into_iter().filter(|(k, v)| allowed.contains(k) && !v.is_null() && v != "").collect()
}

fn build_args(backend: &Backend, inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    match &backend.args {
        Args::Builtin(f) => f(inputs, cfg),
        Args::Declared(row) => {
            let mut out = row.get("args").and_then(Value::as_object).cloned().unwrap_or_default();
            out.extend(chosen(cfg, &backend.id, &backend.fields));
            let prompt_arg = Some(text(row.get("prompt_arg"))).filter(|a| !a.is_empty()).unwrap_or_else(|| "prompt".into());
            out.insert(prompt_arg, json!(need_text(inputs, "prompt", "Prompt")?));
            let image_arg = text(row.get("image_arg"));
            if !image_arg.is_empty() && !path_of(inputs.get("image").unwrap_or(&Value::Null)).is_empty() {
                out.insert(image_arg, json!(need_file(inputs, "image", "Image")?));
            }
            Ok(out)
        }
        Args::Gateway(edit) => if *edit { image_and_prompt(inputs, cfg) } else { prompt(inputs, cfg) },
        Args::Media(row) => media_args(backend, row, inputs, cfg),
    }
}

/// `_pin_types`: a built-in node's input pins by id.
fn pin_types(ntype: &str) -> Fields {
    let spec = catalog::BUILTIN.iter().find(|n| text(n.get("type")) == ntype);
    spec.and_then(|n| n.get("inputs")).and_then(Value::as_array).into_iter().flatten().map(|pin| (text(pin.get("id")), pin.clone())).collect()
}

fn empty(value: &Value) -> bool {
    value.is_null() || value == "" || value.as_array().is_some_and(Vec::is_empty)
}

/// `_declared_media`'s args: each wired pin goes into the tool argument the plugin named. A
/// file this plugin made goes in as its task id (no upload) when it says where.
fn media_args(backend: &Backend, row: &Value, inputs: &Fields, cfg: &Fields) -> Result<Fields, String> {
    let map = |key: &str| row.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
    let mut out = map("args");
    out.extend(chosen(cfg, &backend.id, &backend.fields));
    for (key, arg) in map("cfg") {
        if let Some(value) = cfg.get(&key).filter(|v| !v.is_null() && *v != "") {
            out.insert(pystr(&arg), value.clone());
        }
    }
    let types = pin_types(&text(row.get("node")));
    let task_args = map("task_args");
    let only: Vec<String> = row.get("task_only").and_then(Value::as_array).into_iter().flatten().map(pystr).collect();
    for (pin, arg) in map("pins") {
        let arg = pystr(&arg);
        let spec = types.get(&pin).cloned().unwrap_or_else(|| json!({"label": pin, "type": "text"}));
        let what = Some(text(spec.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| pin.clone());
        let required = spec.get("required").is_some_and(truthy);
        let value = inputs.get(&pin).cloned().unwrap_or(Value::Null);
        let first = match &value {
            Value::Array(items) if !items.is_empty() => items[0].clone(),
            other => other.clone(),
        };
        let made_here = first.is_object() && text(first.get("plugin_id")) == backend.plugin_id && first.get("task_id").is_some_and(truthy);
        if let Some(task_arg) = task_args.get(&pin).filter(|_| made_here) {
            out.insert(pystr(task_arg), json!(pystr(&first["task_id"])));
            continue;
        }
        if only.contains(&pin) {
            return Err(format!("{} needs {what} straight from a {} node.", backend.label, backend.plugin));
        }
        match text(spec.get("type")).as_str() {
            "images" => {
                let items = match &value {
                    Value::Array(items) => items.clone(),
                    other => vec![other.clone()],
                };
                let paths: Vec<String> = items.iter().map(path_of).filter(|p| !p.is_empty()).collect();
                if paths.is_empty() && required {
                    return Err(format!("Nothing in {what}: wire one in or pick it in the details."));
                }
                if !paths.is_empty() {
                    let files = paths.iter().take(4).map(|p| need_file(&one("x", p.clone()), "x", &what)).collect::<Result<Vec<_>, _>>()?;
                    out.insert(arg, json!(crate::store::pyjson::dumps_ascii(&json!(files))));
                }
            }
            "image" | "mesh" if required || !path_of(&value).is_empty() => {
                out.insert(arg, json!(need_file(inputs, &pin, &what)?));
            }
            "number" if !value.is_null() && value != "" => {
                out.insert(arg, json!(number(inputs, &Fields::new(), &pin, 0.0)));
            }
            // Left empty: nothing to send, and no text either.
            "image" | "mesh" | "number" => {}
            _ if required => {
                out.insert(arg, json!(need_text(inputs, &pin, &what)?));
            }
            _ if !empty(&value) => {
                let said = match &value {
                    Value::String(s) => s.clone(),
                    other => crate::store::pyjson::dumps_ascii(other),
                };
                out.insert(arg, json!(said));
            }
            _ => {}
        }
    }
    Ok(out)
}

// --------------------------------------------------------------------------- the table

fn declared(r: &Value) -> Backend {
    let pid = text(r.get("plugin_id"));
    let fields: Vec<Value> = r.get("config_fields").and_then(Value::as_array).into_iter().flatten().filter(|f| f.get("id").is_some_and(truthy)).cloned().collect();
    Backend {
        id: text(r.get("id")), label: text(r.get("label")), plugin: pid.clone(), plugin_id: pid, tool: text(r.get("tool")), node: String::new(), model: String::new(),
        credits: match as_number(r.get("credits").unwrap_or(&Value::Null)) { Num::F(f) if !f.is_finite() => 0, n => n.f() as i64 },
        cost: text(r.get("cost")), paid: r.get("paid") == Some(&Value::Bool(true)), stage: String::new(), declared: false, fields, args: Args::Declared(r.clone()),
    }
}

/// `_declared_media`: a plugin's backend for a built-in node (its made files keep their plugin).
fn declared_media(r: &Value) -> Backend {
    let mut backend = declared(r);
    backend.declared = true;
    backend.stage = text(r.get("stage"));
    backend.args = Args::Media(r.clone());
    backend
}

fn gateway(pid: &str, node: &str, spec: &Value, edit: bool) -> Backend {
    let known = GATEWAY_IMAGES.iter().find(|g| g.0 == pid);
    let name = known.map(|g| g.3.to_string()).unwrap_or_else(|| {
        let mut c = pid.chars();
        c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
    });
    let mut fields: Vec<Value> = spec.get("config_fields").and_then(Value::as_array).into_iter().flatten()
        .filter(|f| !["prompt", "image", "input_image"].contains(&text(f.get("id")).as_str()) && !["image", "images"].contains(&text(f.get("type")).as_str()))
        .map(|f| {
            let mut f = f.clone();
            if f["type"] == "model" {
                f["type"] = json!("text");
            }
            f
        })
        .collect();
    if fields.is_empty() {
        fields.push(json!({"id": "model", "label": "Image model", "type": "text"}));
    }
    Backend {
        id: known.map(|g| g.1.to_string()).unwrap_or_else(|| format!("{pid}_image")), label: format!("{name} image"), plugin: name, plugin_id: pid.into(),
        tool: String::new(), node: node.into(), model: known.map(|g| g.2.to_string()).unwrap_or_default(), credits: 0, cost: String::new(), paid: true,
        stage: String::new(), declared: false, fields, args: Args::Gateway(edit),
    }
}

fn takes_image(spec: &Value) -> bool {
    spec.get("accepts_image") == Some(&Value::Bool(true))
        || spec.get("config_fields").and_then(Value::as_array).into_iter().flatten().any(|f| ["image", "input_image"].contains(&text(f.get("id")).as_str()) || ["image", "images"].contains(&text(f.get("type")).as_str()))
}

/// `table`: the node's backends.
fn table(ntype: &str, plugins: &Plugins, specs: &Fields) -> Vec<Backend> {
    let generators: Vec<&Value> = plugins.contrib.get("automations_image_generators").and_then(Value::as_array).into_iter().flatten()
        .filter(|r| plugins.enabled.contains(&text(r.get("plugin_id")))).collect();
    let mut rows: Vec<Backend> = Vec::new();
    if ntype == "image.generate" || ntype == "image.edit" {
        let edit = ntype == "image.edit";
        let mut mine: Vec<Backend> = generators.iter().filter(|r| !edit || r.get("image_arg").is_some_and(truthy)).map(|r| declared(r)).collect();
        mine.sort_by_key(|b| b.plugin_id != "account");
        rows.extend(mine);
        for (node, spec) in specs.iter().filter(|(t, s)| t.ends_with(".image") && s.get("plugin_id").is_some_and(truthy)) {
            if !edit || takes_image(spec) {
                rows.push(gateway(&text(spec.get("plugin_id")), node, spec, edit));
            }
        }
    }
    rows.extend(builtin(ntype).unwrap_or_default());
    // Then what the plugins turned on here add to this node (Text to Image takes none).
    if ntype != "image.generate" {
        let mut seen: Vec<(String, String)> = Vec::new();
        for r in plugins.contrib.get("automations_media_backends").and_then(Value::as_array).into_iter().flatten() {
            let (pid, id) = (text(r.get("plugin_id")), text(r.get("id")));
            if text(r.get("node")) != ntype || !plugins.enabled.contains(&pid) || id.is_empty() || text(r.get("tool")).is_empty() || seen.contains(&(pid.clone(), id.clone())) {
                continue;
            }
            seen.push((pid, id));
            rows.push(declared_media(r));
        }
    }
    rows
}

/// `_template_requires`' `_media_plugin`: the plugin a media node runs on, its picked
/// backend's, else the first one (the default it was designed with).
pub(crate) fn media_plugin(node: &Value, plugins: &Plugins, specs: &Fields) -> String {
    let ntype = text(node.get("type"));
    if ntype.starts_with("blender.") {
        return "blender".into();
    }
    if ntype == "uefn.import" {
        return "uefn".into();
    }
    let rows = table(&ntype, plugins, specs);
    if rows.is_empty() {
        return String::new();
    }
    let wanted = text(node.get("config").and_then(|c| c.get("backend")));
    if wanted == "agent" || (ntype == "image.edit" && wanted.is_empty()) {
        return String::new(); // any gateway or agent: no one plugin is required
    }
    let row = if wanted.is_empty() { rows.first() } else { rows.iter().find(|r| r.id == wanted) };
    row.map(|r| r.plugin_id.clone()).unwrap_or_default()
}

const AUTO_NODES: [&str; 2] = ["mesh.rig", "mesh.animate"];

/// What stops a backend that can't run: "install", "enable", or "" when nothing known.
fn missing(backend: &Backend, installed: bool, plugins: &Plugins) -> &'static str {
    if backend.plugin_id.is_empty() {
        ""
    } else if !installed {
        "install"
    } else if !plugins.enabled.contains(&backend.plugin_id) {
        "enable"
    } else {
        ""
    }
}

/// `backends_for`: the node's backends for its details dropdown: who makes it (the installed
/// plugin's own name), what it costs, whether it can run here (if not, why and where to fix it).
/// Blocking (each plugin's manifest is read): call it on a blocking thread.
pub(crate) fn backends_for(ntype: &str, plugins: &Plugins, specs: &Fields, mine: &str, data_dir: &Path) -> Vec<Value> {
    let rows = table(ntype, plugins, specs);
    if rows.is_empty() {
        return Vec::new();
    }
    let first: *const Backend = default_row(&rows, mine, plugins, specs);
    let mut out: Vec<Value> = Vec::new();
    for r in &rows {
        let ready = is_ready(r, plugins, specs);
        let manifest = if r.plugin_id.is_empty() { None } else { crate::plugins::store::read_manifest(&data_dir.join("uefn_plugins").join(&r.plugin_id)) };
        let label = manifest.as_ref().and_then(|m| [m.get("label"), m.get("name")].into_iter().flatten().find(|v| truthy(v)).map(pystr)).unwrap_or_else(|| r.plugin.clone());
        let mut row = json!({"id": r.id, "label": r.label, "plugin": label, "plugin_id": r.plugin_id, "credits": r.credits, "cost": cost_text(r), "available": ready});
        if !ready {
            let why = missing(r, manifest.is_some(), plugins);
            row["reason"] = json!(match why {
                "install" => format!("Install the {label} plugin from the Store."),
                "enable" => format!("Turn on the {label} plugin in Plugins."),
                _ => format!("Turn on the {label} plugin in the Store and add its API key."),
            });
            if !why.is_empty() {
                let verb = if why == "install" { "Get" } else { "Turn on" };
                row["setup"] = json!({"kind": why, "route": "settings.store", "item": r.plugin_id, "label": format!("{verb} {label}")});
            }
        }
        if !r.node.is_empty() {
            row["config_fields"] = json!(r.fields);
            row["model"] = json!(r.model);
            row["own_key"] = json!(true);
        } else if !r.fields.is_empty() {
            row["config_fields"] = json!(r.fields);
        }
        if r.paid {
            row["paid"] = json!(true);
        }
        if std::ptr::eq(r, first) {
            row["default"] = json!(true);
        }
        out.push(row);
    }
    if AUTO_NODES.contains(&ntype) {
        let what = if ntype == "mesh.rig" { "by body: humanoid to Meshy, animals to Tripo" } else { "the plugin that rigged it" };
        let any = out.iter().any(|row| row["available"] == true);
        out.insert(0, json!({"id": AUTO, "label": format!("Auto ({what})"), "plugin": "Ducky", "plugin_id": "", "credits": 0, "cost": "What the picked backend costs", "available": any}));
    }
    out
}

fn is_ready(backend: &Backend, plugins: &Plugins, specs: &Fields) -> bool {
    if !backend.node.is_empty() {
        return specs.contains_key(&backend.node);
    }
    plugins.enabled.contains(&backend.plugin_id)
}

fn default_row<'a>(rows: &'a [Backend], mine: &str, plugins: &Plugins, specs: &Fields) -> &'a Backend {
    rows.iter().find(|r| !mine.is_empty() && r.plugin_id == mine && is_ready(r, plugins, specs)).or_else(|| rows.iter().find(|r| is_ready(r, plugins, specs))).unwrap_or(&rows[0])
}

struct Here {
    plugins: Plugins,
    specs: Fields,
    mine: String,
}

fn pick(ntype: &str, wanted: &str, here: &Here) -> Result<Backend, String> {
    let rows = table(ntype, &here.plugins, &here.specs);
    if ntype == "image.generate" && wanted == "agent" {
        return Err("Choose a direct image backend in this node's details. The saved agent backend cannot generate images directly.".into());
    }
    if rows.is_empty() {
        if ntype == "image.generate" {
            return Err("No direct image backend is installed. Turn on an image-capable gateway or image plugin from the Store.".into());
        }
        return Err(format!("No backends for {ntype}."));
    }
    let want = wanted.trim();
    if let Some(found) = rows.iter().find(|r| r.id == want) {
        return Ok(found.clone());
    }
    let by_plugin: Vec<&Backend> = rows.iter().filter(|r| !want.is_empty() && r.plugin_id == want).collect();
    let ready: Vec<&&Backend> = by_plugin.iter().filter(|r| is_ready(r, &here.plugins, &here.specs)).collect();
    if by_plugin.len() == 1 {
        return Ok(by_plugin[0].clone());
    }
    if ready.len() == 1 {
        return Ok((*ready[0]).clone());
    }
    if ntype == "image.generate" && !want.is_empty() {
        let listed: Vec<String> = rows.iter().map(|r| format!("{} ({}, {}{})", r.id, r.plugin, cost_text(r), if is_ready(r, &here.plugins, &here.specs) { "" } else { ", not set up" })).collect();
        return Err(format!("Image backend {want} is unavailable. Image backends here: {}. Choose a direct image backend in this node's details.", listed.join("; ")));
    }
    Ok(default_row(&rows, &here.mine, &here.plugins, &here.specs).clone())
}

fn cost_text(r: &Backend) -> String {
    if !r.cost.is_empty() {
        r.cost.clone()
    } else if !r.node.is_empty() {
        "Your own API key".into()
    } else {
        format!("~{} credits", r.credits)
    }
}

/// `auto_backend`: Rig by body (humanoid → Meshy, else Tripo); Animate: the plugin that rigged it.
fn auto(ntype: &str, inputs: &Fields, cfg: &Fields, here: &Here) -> Result<Backend, String> {
    let rows = table(ntype, &here.plugins, &here.specs);
    let of = |plugin: &str| rows.iter().find(|r| r.plugin_id.contains(plugin) && is_ready(r, &here.plugins, &here.specs)).cloned();
    if ntype == "mesh.animate" {
        let made = match inputs.get("mesh") {
            Some(Value::Array(items)) => items.first().cloned().unwrap_or(Value::Null),
            Some(v) => v.clone(),
            None => Value::Null,
        };
        let plugin = Some(text(made.get("plugin_id"))).filter(|p| !p.is_empty()).unwrap_or_else(|| if text(made.get("backend")).starts_with("meshy") { "meshy".into() } else { String::new() });
        return match (!plugin.is_empty()).then(|| of(&plugin)).flatten() {
            Some(found) => Ok(found),
            None => pick(ntype, "", here),
        };
    }
    let body = Some(first_text(inputs.get("body"), cfg.get("body"))).filter(|b| !b.is_empty()).unwrap_or_else(|| "humanoid".into()).to_lowercase();
    let picked = if ["humanoid", "human", "biped"].contains(&body.as_str()) {
        of("meshy").or_else(|| of("tripo"))
    } else {
        Some(of("tripo").ok_or_else(|| format!("Rig: a {body} body needs the Tripo plugin (Meshy rigs humanoids only). Turn Tripo on in the Store."))?)
    };
    match picked {
        Some(found) => Ok(found),
        None => pick(ntype, "", here),
    }
}

fn first_text(a: Option<&Value>, b: Option<&Value>) -> String {
    [a, b].into_iter().flatten().find(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
}

// --------------------------------------------------------------------------- running

/// `_parse`: a plugin tool's answer (JSON, or text starting with "Error").
fn parse(raw: &Value) -> Result<Fields, String> {
    if let Value::Object(found) = raw {
        return Ok(found.clone());
    }
    let said = pystr(raw).trim().to_string();
    if said.to_lowercase().starts_with("error") {
        let head: String = said.chars().take(12).collect();
        return Err(if head.contains(':') { said.split_once(':').map(|(_, r)| r.trim().to_string()).unwrap_or(said) } else { said });
    }
    match serde_json::from_str::<Value>(&said) {
        Ok(Value::Object(found)) => Ok(found),
        Ok(_) => Err("The tool sent back something unexpected.".into()),
        Err(_) => Err(Some(said.chars().take(300).collect::<String>()).filter(|s| !s.is_empty()).unwrap_or_else(|| "The tool sent nothing back.".into())),
    }
}

/// One plugin tool, its answer parsed.
fn call(run: &Runner, tool: &str, args: Fields) -> Result<Fields, String> {
    let result = run.block_on(services::tool(tool, Value::Object(args), json!({}), TOOL_LIMIT))?;
    if result.get("isError") == Some(&Value::Bool(true)) {
        return Err(pystr(&services::tool_value(&result)));
    }
    parse(&services::tool_value(&result))
}

fn main_file(paths: &[String], kind: &str) -> String {
    let preferred: &[&str] = match kind {
        "image" => &[".png", ".webp", ".jpg", ".jpeg"],
        "mesh" => &[".glb", ".fbx", ".obj", ".usdz", ".gltf", ".stl"],
        _ => &[],
    };
    for ext in preferred {
        if let Some(p) = paths.iter().find(|p| p.to_lowercase().ends_with(ext)) {
            return p.clone();
        }
    }
    paths.iter().find(|p| kind_of(p, "file") == kind).unwrap_or(&paths[0]).clone()
}

/// `_remote`: the generator's own link to the main file.
fn remote(data: &Fields, kind: &str) -> String {
    if kind == "mesh" {
        for fmt in ["glb", "fbx", "obj"] {
            let url = text(data.get("model_urls").and_then(|u| u.get(fmt)));
            if url.starts_with("https://") {
                return url;
            }
        }
        if text(data.get("model_url")).starts_with("https://") {
            return text(data.get("model_url"));
        }
    }
    for item in data.get("results").and_then(Value::as_array).into_iter().flatten() {
        let url = text(item.get("asset"));
        if url.starts_with("https://") && kind_of(url.split('?').next().unwrap_or(""), "") == kind {
            return url;
        }
    }
    String::new()
}

fn failed(why: impl Into<String>, gate: bool) -> Fields {
    let mut out: Fields = [("ok".to_string(), json!(false)), ("error".to_string(), json!(why.into()))].into_iter().collect();
    if gate {
        out.insert("gate".into(), json!(true));
    }
    out
}

fn out_pin(ntype: &str) -> (&'static str, &'static str) {
    OUTPUT.iter().find(|(t, _)| *t == ntype).map(|(_, k)| (*k, *k)).unwrap_or(("mesh", "mesh"))
}

fn run_gateway(run: &Runner, ntype: &str, backend: &Backend, cfg: &Fields, inputs: &Fields, folder: &Path) -> Fields {
    let args = match build_args(backend, inputs, cfg) {
        Ok(a) => a,
        Err(why) => return failed(why, true),
    };
    let mut config = json!({"model": backend.model});
    for (k, v) in chosen(cfg, &backend.id, &backend.fields) {
        config[k] = v;
    }
    config["prompt"] = args.get("prompt").cloned().unwrap_or(Value::Null);
    if let Some(picture) = args.get("image").filter(|p| truthy(p)) {
        config["image"] = picture.clone();
    }
    let asked = json!({"type": backend.node, "ctx": {"config": config, "payload": {}}});
    let data = match run.block_on(services::plugin_op(&backend.plugin_id, "run_node", asked, TOOL_LIMIT)) {
        Ok(d) => d,
        Err(why) => return failed(format!("{}: {why}", backend.label), false),
    };
    if data.get("ok") != Some(&Value::Bool(true)) {
        let reason = Some(text(data.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "no picture came back".into());
        return failed(format!("{} failed: {reason}", backend.label), false);
    }
    let made = Some(text(data.get("path"))).filter(|p| !p.is_empty())
        .or_else(|| data.get("files").and_then(Value::as_array).into_iter().flatten().find_map(|f| f.get("path").map(|p| text(Some(p)))))
        .unwrap_or_default();
    if made.is_empty() || !Path::new(&made).is_file() {
        return failed(format!("{} finished but sent no picture back.", backend.label), false);
    }
    let kept = folder.join(file_name(&made));
    if let Err(e) = std::fs::create_dir_all(folder).and_then(|_| std::fs::copy(&made, &kept)) {
        return failed(e.to_string(), false);
    }
    let kept = kept.to_string_lossy().to_string();
    let data_dir = run.api.repos.data_dir();
    let (pin, kind) = out_pin(ntype);
    let mut r = file_ref(&kept, kind);
    r["provider"] = json!(backend.plugin);
    r["backend"] = json!(backend.id);
    let mut out = Fields::new();
    out.insert("ok".into(), json!(true));
    out.insert("outputs".into(), json!({pin: with_url(data_dir, &r), "files": [with_url(data_dir, &file_ref(&kept, kind))]}));
    out.insert("result".into(), json!({"backend": backend.label, "credits": 0, "billed_to": format!("{} API key", backend.plugin), "files": [kept]}));
    out
}

fn run_once(run: &Runner, ntype: &str, backend: &Backend, cfg: &Fields, inputs: &Fields, folder: &Path, credits_for: i64) -> Fields {
    let spend = cfg.get("spend") == Some(&Value::Bool(true));
    if !backend.node.is_empty() {
        if !spend {
            return failed(format!("{} is billed to your {} API key. Turn on Spend credits in this node's details to let it run.", backend.label, backend.plugin), true);
        }
        return run_gateway(run, ntype, backend, cfg, inputs, folder);
    }
    let paid = backend.credits > 0 || backend.paid;
    if paid && !spend {
        let price = Some(backend.cost.clone()).filter(|c| !c.is_empty()).unwrap_or_else(|| format!("about {} credits", backend.credits * credits_for));
        return failed(format!("{} costs {price} a run. Turn on Spend credits in this node's details to let it run.", backend.label), true);
    }
    let mut args = match build_args(backend, inputs, cfg) {
        Ok(a) => a,
        Err(why) => return failed(why, true),
    };
    args.insert("wait".into(), json!(true));
    args.insert("output_dir".into(), json!(folder.to_string_lossy()));
    if paid {
        args.insert("confirm_spend".into(), json!(true));
    }
    let data = match call(run, &backend.tool, args) {
        Ok(d) => d,
        Err(why) => return failed(format!("{}: {why}", backend.label), false),
    };
    let status = text(data.get("status")).to_uppercase();
    if data.get("failed").is_some_and(truthy) || ["FAILED", "CANCELED", "CANCELLED"].contains(&status.as_str()) {
        let reason = ["failure_reason", "error", "status"].iter().find_map(|k| data.get(*k).filter(|v| truthy(v)).map(pystr)).unwrap_or_default();
        return failed(format!("{} failed: {reason}", backend.label), false);
    }
    let paths: Vec<String> = data.get("downloaded").and_then(Value::as_array).into_iter().flatten().filter(|p| truthy(p)).map(pystr).collect();
    let (pin, kind) = out_pin(ntype);
    if paths.is_empty() {
        return failed(format!("{} finished but sent no files back.", backend.label), false);
    }
    let wanted = if ntype == "mesh.convert" { text(cfg.get("format")).to_lowercase() } else { String::new() };
    let main = paths.iter().find(|p| !wanted.is_empty() && p.to_lowercase().ends_with(&format!(".{wanted}"))).cloned().unwrap_or_else(|| main_file(&paths, kind));
    let mut r = file_ref(&main, kind);
    r["provider"] = json!(backend.plugin);
    r["backend"] = json!(backend.id);
    if backend.declared {
        r["plugin_id"] = json!(backend.plugin_id);
    }
    let task = data.get("task_id").filter(|t| truthy(t)).map(pystr);
    if let Some(task) = &task {
        r["task_id"] = json!(task);
    }
    if !backend.stage.is_empty() {
        r["stage"] = json!(backend.stage);
    }
    let link = remote(&data, kind);
    if !link.is_empty() {
        r["remote"] = json!(link);
    }
    let data_dir = run.api.repos.data_dir();
    let files: Vec<Value> = paths.iter().map(|p| {
        let mut f = file_ref(p, &kind_of(p, "file"));
        if let Some(task) = &task {
            f["task_id"] = json!(task);
        }
        with_url(data_dir, &f)
    }).collect();
    let mut result = json!({"backend": backend.label, "credits": backend.credits, "files": files.iter().map(|f| f["path"].clone()).collect::<Vec<_>>()});
    if !backend.cost.is_empty() {
        result["cost"] = json!(backend.cost);
    }
    let mut out = Fields::new();
    out.insert("ok".into(), json!(true));
    out.insert("outputs".into(), json!({pin: with_url(data_dir, &r), "files": files}));
    out.insert("result".into(), result);
    out
}

fn run_animations(run: &Runner, backend: &Backend, cfg: &Fields, inputs: &Fields, folder: &Path) -> Fields {
    let actions: Vec<Value> = if backend.declared {
        match action_names(inputs, cfg) {
            Ok(a) => a.into_iter().map(Value::from).collect(),
            Err(why) => return failed(why, true),
        }
    } else {
        match action_ids(inputs, cfg) {
            Ok(a) => a.into_iter().map(Value::from).collect(),
            Err(why) => return failed(why, true),
        }
    };
    let (mut meshes, mut files) = (Vec::new(), Vec::new());
    for (n, action) in actions.iter().enumerate() {
        let one_of = if backend.declared { action.clone() } else { json!([action]) };
        let safe: String = pystr(action).chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(40).collect();
        let mut with = inputs.clone();
        with.insert("actions".into(), one_of);
        let mut step = run_once(run, "mesh.animate", backend, cfg, &with, &folder.join(format!("{}-{safe}", n + 1)), actions.len() as i64);
        if step.get("ok") != Some(&Value::Bool(true)) {
            if !meshes.is_empty() {
                let why = format!("Animation {}: {}", pystr(action), text(step.get("error")));
                step.insert("error".into(), json!(why));
            }
            return step;
        }
        meshes.push(step["outputs"]["mesh"].clone());
        files.extend(step["outputs"]["files"].as_array().cloned().unwrap_or_default());
    }
    let mut out = Fields::new();
    out.insert("ok".into(), json!(true));
    out.insert("outputs".into(), json!({"mesh": meshes[0], "meshes": meshes, "files": files}));
    out.insert("result".into(), json!({"backend": backend.label, "animations": actions, "credits": backend.credits * actions.len() as i64}));
    out
}

/// `run_media`: the backend picked in the details; with Fallback on, then each other one set up.
fn run_media(run: &Runner, ntype: &str, cfg: &Fields, inputs: &Fields, folder: &Path) -> Fields {
    let here = run.block_on(async {
        let plugins = catalog::plugins(&run.api).await;
        let key = if ntype.starts_with("image.") { "default_image_provider" } else { "default_mesh_provider" };
        let mine = match crate::api::settings::load(&run.api).await {
            Ok(settings) => settings.get(key).as_str().unwrap_or_default().trim().to_string(),
            Err(_) => String::new(),
        };
        Here { specs: catalog::node_specs(&plugins), plugins, mine }
    });
    let first = if text(cfg.get("backend")) == AUTO { auto(ntype, inputs, cfg, &here) } else { pick(ntype, &text(cfg.get("backend")), &here) };
    let first = match first {
        Ok(b) => b,
        Err(why) => return failed(why, false),
    };
    if ntype == "mesh.animate" {
        return run_animations(run, &first, cfg, inputs, folder);
    }
    if cfg.get("fallback") != Some(&Value::Bool(true)) {
        return run_once(run, ntype, &first, cfg, inputs, folder, 1);
    }
    let mut order = vec![first.clone()];
    order.extend(table(ntype, &here.plugins, &here.specs).into_iter().filter(|r| r.id != first.id));
    let mut errors: Vec<String> = Vec::new();
    for (i, backend) in order.iter().enumerate() {
        if i > 0 && !is_ready(backend, &here.plugins, &here.specs) {
            continue;
        }
        let mut step = run_once(run, ntype, backend, cfg, inputs, folder, 1);
        if step.get("ok") == Some(&Value::Bool(true)) {
            if !errors.is_empty() {
                if let Some(Value::Object(result)) = step.get_mut("result") {
                    result.insert("fell_back_after".into(), json!(errors));
                }
            }
            return step;
        }
        if step.get("gate").is_some_and(truthy) {
            return step;
        }
        errors.push(Some(text(step.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "failed".into()));
    }
    failed(format!("Every backend failed: {}", errors.join(" · ")), false)
}

// --------------------------------------------------------------------------- send on

/// The files to import, or why none of them is: all are looked at first, so a list is never
/// left half imported.
fn importable(items: &[Value]) -> Result<Vec<String>, String> {
    let paths: Vec<String> = items.iter().take(50).map(path_of).collect();
    for path in &paths {
        if is_remote(path) {
            return Err("Send to UEFN takes files on this PC; wire a generator's file or pick one.".into());
        }
        if !Path::new(path).is_file() {
            return Err(format!("{} isn't on this PC any more.", file_name(path)));
        }
        if let Some(why) = crate::bridge::import_check::no_importer(Path::new(path)) {
            return Err(why);
        }
    }
    Ok(paths)
}

/// `send_to_uefn`: import files into the open UEFN project's Content Browser.
fn send_to_uefn(run: &Runner, cfg: &Fields, inputs: &Fields) -> Fields {
    let raw = inputs.get("file").cloned().unwrap_or(Value::Null);
    let items: Vec<Value> = (if let Value::Array(items) = raw { items } else { vec![raw] }).into_iter().filter(|i| !path_of(i).is_empty()).collect();
    if items.is_empty() {
        return failed("Nothing in File: wire a model, picture or sound in.", false);
    }
    let folder = Some(first_text(inputs.get("folder"), cfg.get("folder"))).filter(|f| !f.is_empty()).unwrap_or_else(|| "Ducky".into());
    let mut assets: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let paths = match importable(&items) {
        Ok(paths) => paths,
        Err(why) => return failed(why, false),
    };
    for path in paths {
        let args = json!({"source_file": path, "destination_path": folder, "replace_existing": cfg.get("replace") != Some(&Value::Bool(false))});
        let data = match call(run, "import_asset", args.as_object().cloned().unwrap_or_default()) {
            Ok(d) => d,
            Err(why) => return failed(format!("UEFN didn't take {}: {why}", file_name(&path)), false),
        };
        if data.get("ok") == Some(&Value::Bool(false)) || data.get("error").is_some_and(truthy) {
            let why = data.get("error").filter(|e| truthy(e)).map(pystr).unwrap_or_else(|| crate::store::pyjson::repr(&Value::Object(data.clone())));
            return failed(format!("UEFN didn't take {}: {why}", file_name(&path)), false);
        }
        let body = data.get("result").and_then(Value::as_object).cloned().unwrap_or(data);
        warnings.extend(body.get("warnings").and_then(Value::as_array).into_iter().flatten().map(|said| format!("{}: {}", file_name(&path), pystr(said))));
        let imported: Vec<String> = body.get("imported").and_then(Value::as_array).into_iter().flatten().filter(|e| truthy(e)).map(pystr).collect();
        if body.contains_key("imported") && imported.is_empty() {
            return failed(format!("UEFN imported nothing from {}; check its format.", file_name(&path)), false);
        }
        let stem = Path::new(&path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let at = Some(text(body.get("destination_path"))).filter(|d| !d.is_empty()).unwrap_or_else(|| folder.clone());
        if imported.is_empty() {
            assets.push(format!("{at}/{stem}"));
        } else {
            assets.extend(imported);
        }
    }
    let mut out = Fields::new();
    out.insert("ok".into(), json!(true));
    out.insert("outputs".into(), json!({"asset": assets[0], "assets": assets}));
    let mut result = json!({"imported": assets, "folder": folder});
    if !warnings.is_empty() {
        result["warnings"] = json!(warnings);
    }
    out.insert("result".into(), result);
    out
}

/// Python's `repr` of a path, for the Blender scripts.
fn py_str(path: &str) -> String {
    crate::store::pyjson::repr(&json!(path))
}

const IMPORT_CODE: &str = r#"
import bpy
SRC = {src}
ext = SRC.lower().rsplit(".", 1)[-1]
old = set(bpy.data.objects)
if ext in ("glb", "gltf"):
    bpy.ops.import_scene.gltf(filepath=SRC)
elif ext == "fbx":
    bpy.ops.import_scene.fbx(filepath=SRC)
elif ext == "obj":
    bpy.ops.wm.obj_import(filepath=SRC)
elif ext == "stl":
    bpy.ops.wm.stl_import(filepath=SRC)
else:
    raise ValueError("Blender opens GLB, FBX, OBJ or STL here")
result = {"objects": [o.name for o in bpy.data.objects if o not in old]}
"#;

const RENDER_CODE: &str = r#"
import bpy, math
from mathutils import Vector
SRC = {src}
OUT = {out}
W, H = {width}, {height}
before_scene = bpy.context.window_manager.windows[0].scene if bpy.context.window_manager.windows else bpy.context.scene
scene = bpy.data.scenes.new("Ducky render")
win = bpy.context.window_manager.windows[0] if bpy.context.window_manager.windows else None
if win:
    win.scene = scene
old = set(bpy.data.objects)
ext = SRC.lower().rsplit(".", 1)[-1]
if ext in ("glb", "gltf"):
    bpy.ops.import_scene.gltf(filepath=SRC)
elif ext == "fbx":
    bpy.ops.import_scene.fbx(filepath=SRC)
elif ext == "obj":
    bpy.ops.wm.obj_import(filepath=SRC)
else:
    raise ValueError("Blender render takes GLB, FBX or OBJ")
made = [o for o in bpy.data.objects if o not in old]
for o in made:
    if o.name not in scene.collection.all_objects:
        scene.collection.objects.link(o)
pts = [o.matrix_world @ Vector(c) for o in made if o.type == "MESH" for c in o.bound_box]
lo = Vector((min(p.x for p in pts), min(p.y for p in pts), min(p.z for p in pts)))
hi = Vector((max(p.x for p in pts), max(p.y for p in pts), max(p.z for p in pts)))
center, radius = (lo + hi) / 2, max((hi - lo).length / 2, 0.01)
cam = bpy.data.objects.new("Ducky camera", bpy.data.cameras.new("Ducky camera"))
scene.collection.objects.link(cam)
cam.location = center + Vector((1.0, -1.4, 0.8)).normalized() * radius * 3.2
cam.rotation_euler = (center - cam.location).to_track_quat("-Z", "Y").to_euler()
scene.camera = cam
sun = bpy.data.objects.new("Ducky light", bpy.data.lights.new("Ducky light", "SUN"))
sun.rotation_euler = (math.radians(50), 0, math.radians(30))
scene.collection.objects.link(sun)
world = bpy.data.worlds.new("Ducky world")
world.color = (0.05, 0.05, 0.05)
scene.world = world
for engine in ("BLENDER_EEVEE_NEXT", "BLENDER_EEVEE", "CYCLES"):
    try:
        scene.render.engine = engine
        break
    except TypeError:
        continue
note = ""
if scene.render.engine == "CYCLES" and scene.cycles.use_denoising:
    import _cycles
    if not getattr(_cycles, "with_openimagedenoise", True):
        scene.cycles.use_denoising = False
        note = "This Blender has no OpenImageDenoise, so the render is not denoised."
scene.render.resolution_x, scene.render.resolution_y = W, H
scene.render.film_transparent = {transparent}
scene.render.image_settings.file_format = "PNG"
scene.render.filepath = OUT
bpy.ops.render.render(write_still=True, scene=scene.name)
for o in made + [cam, sun]:
    bpy.data.objects.remove(o, do_unlink=True)
if win:
    win.scene = before_scene
bpy.data.scenes.remove(scene)
result = {"image": OUT, "objects": len(made), "note": note}
"#;

const EXPORT_CODE: &str = r#"
import bpy
OUT = {out}
bpy.ops.export_scene.gltf(filepath=OUT, export_format="GLB", use_selection={selected})
result = {"mesh": OUT}
"#;

fn blender(run: &Runner, code: String) -> Result<Fields, String> {
    let data = call(run, "blender_execute_blender_code", one("code", code)).map_err(|why| if why.contains("not found") || why.contains("Unknown tool") { "Turn on the Blender plugin and open Blender with its MCP add-on.".into() } else { why })?;
    if data.get("ok") == Some(&Value::Bool(false)) || data.get("error").is_some_and(truthy) {
        return Err(["error", "stderr"].iter().find_map(|k| data.get(*k).filter(|v| truthy(v)).map(pystr)).unwrap_or_else(|| "Blender didn't run it.".into()));
    }
    Ok(data.get("result").and_then(Value::as_object).cloned().unwrap_or_default())
}

fn open_in_blender(run: &Runner, inputs: &Fields) -> Fields {
    let path = match need_file(inputs, "mesh", "3D model") {
        Ok(p) => p,
        Err(why) => return failed(why, false),
    };
    match blender(run, IMPORT_CODE.replace("{src}", &py_str(&path))) {
        Ok(result) => {
            let mut out = Fields::new();
            out.insert("ok".into(), json!(true));
            out.insert("outputs".into(), json!({"mesh": inputs.get("mesh")}));
            out.insert("result".into(), Value::Object(result));
            out
        }
        Err(why) => failed(format!("Blender: {why}"), false),
    }
}

fn blender_render(run: &Runner, cfg: &Fields, inputs: &Fields, folder: &Path) -> Fields {
    let path = match need_file(inputs, "mesh", "3D model") {
        Ok(p) => p,
        Err(why) => return failed(why, false),
    };
    let _ = std::fs::create_dir_all(folder);
    let out_png: PathBuf = folder.join("render.png");
    let out_s = out_png.to_string_lossy().to_string();
    let size = (number(inputs, cfg, "size", 1024.0) as i64).to_string();
    let code = RENDER_CODE.replace("{src}", &py_str(&path)).replace("{out}", &py_str(&out_s)).replace("{width}", &size).replace("{height}", &size)
        .replace("{transparent}", if cfg.get("transparent") == Some(&Value::Bool(false)) { "False" } else { "True" });
    let done = match blender(run, code) {
        Ok(d) => d,
        Err(why) => return failed(format!("Blender: {why}"), false),
    };
    if !out_png.is_file() {
        return failed("Blender finished but wrote no picture.", false);
    }
    let mut out = Fields::new();
    out.insert("ok".into(), json!(true));
    out.insert("outputs".into(), json!({"image": with_url(run.api.repos.data_dir(), &file_ref(&out_s, "image"))}));
    if done.get("note").is_some_and(truthy) {
        out.insert("note".into(), done["note"].clone());
    }
    out
}

fn blender_export(run: &Runner, cfg: &Fields, folder: &Path) -> Fields {
    let _ = std::fs::create_dir_all(folder);
    let out_glb = folder.join("scene.glb");
    let out_s = out_glb.to_string_lossy().to_string();
    let code = EXPORT_CODE.replace("{out}", &py_str(&out_s)).replace("{selected}", if cfg.get("selected") == Some(&Value::Bool(true)) { "True" } else { "False" });
    if let Err(why) = blender(run, code) {
        return failed(format!("Blender: {why}"), false);
    }
    if !out_glb.is_file() {
        return failed("Blender finished but wrote no GLB.", false);
    }
    let mut out = Fields::new();
    out.insert("ok".into(), json!(true));
    out.insert("outputs".into(), json!({"mesh": with_url(run.api.repos.data_dir(), &file_ref(&out_s, "mesh"))}));
    out
}

/// The image / 3D / send-on step types, or None when `ntype` isn't one.
pub fn run(run: &Runner, node: &Value, ntype: &str, cfg: &Fields, values: &Fields) -> Option<Fields> {
    let folder = || super::steps::node_folder(run, &text(node.get("id")));
    Some(match ntype {
        t if is_media(t) => {
            let mut cfg = cfg.clone();
            if run.person {
                cfg.insert("spend".into(), json!(true)); // a person pressed play: that is the approval
            }
            run_media(run, t, &cfg, values, &folder())
        }
        "uefn.import" => send_to_uefn(run, cfg, values),
        "blender.open" => open_in_blender(run, values),
        "blender.render" => blender_render(run, cfg, values, &folder()),
        "blender.export" => blender_export(run, cfg, &folder()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(v: Value) -> Fields {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn a_kind_uefn_has_no_importer_for_is_named_before_anything_is_imported() {
        let dir = std::env::temp_dir().join(format!("wf-send-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| {
            std::fs::write(dir.join(name), b"x").unwrap();
            json!(dir.join(name).to_string_lossy())
        };
        let (good, bad) = (file("car.glb"), file("car.STL"));
        assert_eq!(importable(&[good.clone(), bad]).unwrap_err(), "UEFN can't import .stl files. Turn car.STL into FBX or GLB first.");
        assert_eq!(importable(std::slice::from_ref(&good)).unwrap(), [good.as_str().unwrap()]);
        assert_eq!(importable(&[good, json!(dir.join("gone.png").to_string_lossy())]).unwrap_err(), "gone.png isn't on this PC any more.");
        assert!(importable(&[json!("https://a.b/c.glb")]).unwrap_err().contains("files on this PC"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn animation_numbers_like_python() {
        assert_eq!(action_ids(&fields(json!({"actions": "12, 35 101 12"})), &Fields::new()), Ok(vec![12, 35, 101]));
        assert!(action_ids(&fields(json!({"actions": "0"})), &Fields::new()).unwrap_err().starts_with("Walking"));
        assert!(action_ids(&fields(json!({"actions": "idle"})), &Fields::new()).unwrap_err().contains("'idle'"));
        assert_eq!(action_names(&fields(json!({"actions": "idle, walk idle"})), &Fields::new()), Ok(vec!["idle".into(), "walk".into()]));
    }

    #[test]
    fn picks_and_gates_backends() {
        let mut plugins = Plugins::default();
        plugins.enabled.insert("studio3d".into());
        let here = Here { plugins, specs: Fields::new(), mine: String::new() };
        assert_eq!(pick("mesh.generate", "", &here).map(|b| b.id), Ok("tripo".into()));
        assert_eq!(pick("mesh.generate", "meshy", &here).map(|b| b.id), Ok("meshy_text_to_3d".into()));
        assert!(pick("image.generate", "", &here).map(|b| b.id).unwrap_err().starts_with("No direct image backend"));
        assert_eq!(parse(&json!("Error: no key")), Err("no key".into()));
        assert_eq!(main_file(&["a.fbx".into(), "a.glb".into()], "mesh"), "a.glb");
    }

    /// What a host answers for a Tripo plugin that adds a Text to 3D and a Rig backend.
    fn tripo() -> Plugins {
        let contrib = std::sync::Arc::new(json!({"automations_media_backends": [
            {"plugin_id": "tripo", "node": "mesh.generate", "id": "tripo_text", "label": "Tripo text", "tool": "tripo_text_to_model", "credits": 20,
             "pins": {"prompt": "prompt"}, "args": {"model_version": "v3"}, "cfg": {"style": "style"}},
            {"plugin_id": "tripo", "node": "mesh.generate", "id": "tripo_text", "label": "Again", "tool": "tripo_again"},
            {"plugin_id": "tripo", "node": "mesh.rig", "id": "tripo_rig", "label": "Tripo rig", "tool": "tripo_rig", "stage": "rig",
             "pins": {"mesh": "original_model_task_id", "height": "height"}, "task_args": {"mesh": "original_model_task_id"}, "task_only": ["mesh"]},
        ]}));
        let mut plugins = Plugins { contrib, ..Default::default() };
        plugins.enabled.insert("tripo".into());
        plugins
    }

    #[test]
    fn a_plugins_backend_joins_its_node_after_the_built_in_ones() {
        let plugins = tripo();
        let ids: Vec<String> = table("mesh.generate", &plugins, &Fields::new()).into_iter().map(|b| b.id).collect();
        assert_eq!(ids.first().map(String::as_str), Some("meshy_text_to_3d"));
        assert_eq!(ids.iter().filter(|id| *id == "tripo_text").count(), 1, "one row per plugin and id: {ids:?}");
        assert_eq!(ids.last().map(String::as_str), Some("tripo_text"));
        assert!(table("image.generate", &plugins, &Fields::new()).is_empty(), "Text to Image takes no media backends");

        let listed = backends_for("mesh.generate", &plugins, &Fields::new(), "", Path::new("no-such-data-dir"));
        let mine = listed.iter().find(|r| r["id"] == "tripo_text").unwrap();
        assert_eq!((mine["available"].clone(), mine["cost"].clone(), mine["default"].clone()), (json!(true), json!("~20 credits"), json!(true)));
        let meshy = listed.iter().find(|r| r["id"] == "meshy_text_to_3d").unwrap();
        assert_eq!(meshy["available"], false);
        assert_eq!(meshy["reason"], "Install the Meshy plugin from the Store.");
        assert_eq!(meshy["setup"], json!({"kind": "install", "route": "settings.store", "item": "meshy", "label": "Get Meshy"}));
        assert_eq!(backends_for("mesh.rig", &plugins, &Fields::new(), "", Path::new("no-such-data-dir"))[0]["id"], AUTO);

        // Turned off: neither listed nor picked.
        let mut off = plugins.clone();
        off.enabled.clear();
        assert!(!table("mesh.generate", &off, &Fields::new()).iter().any(|b| b.plugin_id == "tripo"));
        let here = Here { plugins: off, specs: Fields::new(), mine: String::new() };
        assert_ne!(pick("mesh.generate", "tripo_text", &here).map(|b| b.id), Ok("tripo_text".into()));
    }

    #[test]
    fn a_plugins_backend_gets_the_pins_python_gave_it() {
        let plugins = tripo();
        let rows = table("mesh.generate", &plugins, &Fields::new());
        let text_row = rows.iter().find(|b| b.id == "tripo_text").unwrap();
        assert_eq!(text_row.tool, "tripo_text_to_model");
        let args = build_args(text_row, &fields(json!({"prompt": " a red fox "})), &fields(json!({"style": "cartoon", "gateway_config": {"tripo_text": {"model_version": "v2"}}}))).unwrap();
        assert_eq!(Value::Object(args), json!({"model_version": "v3", "style": "cartoon", "prompt": "a red fox"}));
        assert!(build_args(text_row, &Fields::new(), &Fields::new()).unwrap_err().starts_with("Nothing in Prompt"));

        let rig = table("mesh.rig", &plugins, &Fields::new()).into_iter().find(|b| b.id == "tripo_rig").unwrap();
        assert!(rig.declared && rig.stage == "rig");
        let made = fields(json!({"mesh": {"path": "x.glb", "plugin_id": "tripo", "task_id": "t-1"}, "height": 1.8}));
        assert_eq!(Value::Object(build_args(&rig, &made, &Fields::new()).unwrap()), json!({"original_model_task_id": "t-1", "height": 1.8}));
        let elsewhere = fields(json!({"mesh": {"path": "x.glb", "plugin_id": "meshy", "task_id": "m-1"}}));
        assert_eq!(build_args(&rig, &elsewhere, &Fields::new()).unwrap_err(), "Tripo rig needs 3D model straight from a tripo node.");
    }

    #[test]
    fn a_template_needs_the_plugin_its_media_node_runs_on() {
        let plugins = tripo();
        let node = |ntype: &str, backend: &str| json!({"type": ntype, "config": {"backend": backend}});
        assert_eq!(media_plugin(&node("mesh.generate", "tripo_text"), &plugins, &Fields::new()), "tripo");
        assert_eq!(media_plugin(&node("mesh.generate", ""), &plugins, &Fields::new()), "meshy");
        assert_eq!(media_plugin(&node("image.edit", ""), &plugins, &Fields::new()), "");
        assert_eq!(media_plugin(&node("blender.render", ""), &plugins, &Fields::new()), "blender");
        assert_eq!(media_plugin(&node("text.join", ""), &plugins, &Fields::new()), "");
    }
}
