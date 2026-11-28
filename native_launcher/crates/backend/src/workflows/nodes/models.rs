//! Steps that ask a model (`runner.py`'s `_ask_node`, `_vision_node`, `_extract_node`,
//! `_translate_node`, `_pick_node`, `_origin_text_node`, `_auto_scale_node`): the prompt
//! each one writes and what it makes of the answer. The answer itself comes from
//! [`Complete`], which the runner points at the model gateway.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::files::path_of;
use super::{as_list, glb, py_text, Fields};
use super::super::graph::text;

pub const TYPES: [&str; 7] = ["llm.ask", "llm.vision", "llm.extract", "llm.translate", "llm.pick", "mesh.origin_text", "mesh.auto_scale"];

static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^```(?:json)?\s*|\s*```$").expect("fence pattern"));

/// One question to a model: the node's model pick ("" = the app's default), its system
/// prompt, the prompt, and pictures (paths) for a model that can see.
pub struct Ask {
    pub model: String,
    pub system: String,
    pub prompt: String,
    pub images: Vec<String>,
}

/// The model's text and the model that answered; Err: why there is no answer.
pub type Complete<'a> = dyn FnMut(Ask) -> Result<(String, String), String> + 'a;

fn ask(cfg: &Fields, prompt: String, system: bool, images: Vec<String>) -> Ask {
    Ask { model: text(cfg.get("model")).trim().to_string(), system: if system { text(cfg.get("system")).trim().to_string() } else { String::new() }, prompt, images }
}

/// `_model_text`.
fn model_text(inputs: &Fields, pin: &str) -> String {
    match inputs.get(pin) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(v) => py_text(v).trim().to_string(),
        None => String::new(),
    }
}

/// `_json_in`: the JSON object or list in a model's answer (it may wrap it in ``` or words).
pub fn json_in(answer: &str) -> Result<Value, String> {
    let cleaned = FENCE.replace_all(answer.trim(), "").to_string();
    for (opener, closer) in [('{', '}'), ('[', ']')] {
        if let (Some(start), Some(end)) = (cleaned.find(opener), cleaned.rfind(closer)) {
            if end > start {
                if let Ok(found) = serde_json::from_str::<Value>(&cleaned[start..=end]) {
                    return Ok(found);
                }
            }
        }
    }
    Err("The model's answer wasn't JSON. Try a stronger model or simpler fields.".into())
}

fn done(outputs: Value, result: Value) -> Fields {
    [("ok".to_string(), json!(true)), ("outputs".to_string(), outputs), ("result".to_string(), result)].into_iter().collect()
}

fn ask_node(cfg: &Fields, inputs: &Fields, complete: &mut Complete) -> Result<Fields, String> {
    let prompt = py_text(inputs.get("prompt").unwrap_or(&Value::Null)).trim().to_string();
    if prompt.is_empty() {
        return Err("Nothing in Prompt: wire text in or type it in the details.".into());
    }
    let parts: Vec<String> = [py_text(inputs.get("context").unwrap_or(&Value::Null)).trim().to_string(), prompt].into_iter().filter(|p| !p.is_empty()).collect();
    let (answer, model) = complete(ask(cfg, parts.join("\n\n"), true, Vec::new()))?;
    Ok(done(json!({"text": answer}), json!({"model": model})))
}

fn vision_node(cfg: &Fields, inputs: &Fields, complete: &mut Complete) -> Result<Fields, String> {
    let raw = inputs.get("image").cloned().unwrap_or(Value::Null);
    let items = if let Value::Array(items) = raw { items } else { vec![raw] };
    let pictures: Vec<String> = items.iter().map(path_of).filter(|p| !p.is_empty()).collect();
    if pictures.is_empty() {
        return Err("Nothing in Image: wire an image in or pick one in the details.".into());
    }
    let question = Some(model_text(inputs, "prompt")).filter(|q| !q.is_empty()).unwrap_or_else(|| "Describe this image in detail.".into());
    let (answer, model) = complete(ask(cfg, question, true, pictures))?;
    Ok(done(json!({"text": answer}), json!({"model": model})))
}

fn extract_node(cfg: &Fields, inputs: &Fields, complete: &mut Complete) -> Result<Fields, String> {
    let body = model_text(inputs, "text");
    if body.is_empty() {
        return Err("Nothing in Text: wire text in or type it in the details.".into());
    }
    let fields: Vec<String> = cfg.get("names").and_then(Value::as_array).into_iter().flatten().map(|n| crate::store::pyjson::pystr(n).trim().to_string()).filter(|n| !n.is_empty()).collect();
    if fields.is_empty() {
        return Err("Name the fields to fill in this node's details.".into());
    }
    let prompt = format!(
        "Read the text below and fill these fields: {}. Answer with only one JSON object with exactly those keys; use null when the text doesn't say.\n\nText:\n{body}",
        fields.join(", ")
    );
    let (answer, model) = complete(ask(cfg, prompt, true, Vec::new()))?;
    let data = match json_in(&answer)? {
        Value::Object(o) => o,
        other => [(fields[0].clone(), other)].into_iter().collect(),
    };
    let filled: Fields = fields.iter().map(|n| (n.clone(), data.get(n).cloned().unwrap_or(Value::Null))).collect();
    let mut outputs = filled.clone();
    outputs.insert("data".into(), Value::Object(filled));
    Ok(done(Value::Object(outputs), json!({"model": model})))
}

fn translate_node(cfg: &Fields, inputs: &Fields, complete: &mut Complete) -> Result<Fields, String> {
    let body = model_text(inputs, "text");
    if body.is_empty() {
        return Err("Nothing in Text: wire text in or type it in the details.".into());
    }
    let wired = inputs.get("language").filter(|v| super::super::expr::truthy(v)).map(py_text).unwrap_or_else(|| text(cfg.get("language")));
    let language = Some(wired.trim().to_string()).filter(|l| !l.is_empty()).unwrap_or_else(|| "English".into());
    let prompt = format!("Translate this into {language}. Answer with only the translation, keeping its formatting.\n\n{body}");
    let (answer, model) = complete(ask(cfg, prompt, false, Vec::new()))?;
    Ok(done(json!({"text": answer.trim()}), json!({"model": model, "language": language})))
}

/// `_describe_item`.
fn describe(item: &Value) -> String {
    if item.get("path").is_some_and(super::super::expr::truthy) {
        return ["name", "description", "caption"].iter().filter_map(|k| item.get(*k).filter(|v| super::super::expr::truthy(v))).map(crate::store::pyjson::pystr).collect::<Vec<_>>().join(" · ");
    }
    py_text(item).chars().take(300).collect()
}

fn pick_node(cfg: &Fields, inputs: &Fields, complete: &mut Complete) -> Result<Fields, String> {
    let items = as_list(inputs.get("list").unwrap_or(&Value::Null));
    if items.is_empty() {
        return Ok([("ok".to_string(), json!(true)), ("outputs".to_string(), json!({"list": [], "item": null, "count": 0}))].into_iter().collect());
    }
    let wanted = model_text(inputs, "prompt");
    if wanted.is_empty() {
        return Err("Nothing in Prompt: say what to look for.".into());
    }
    let numbered: Vec<String> = items.iter().take(500).enumerate().map(|(n, item)| format!("{n}. {}", describe(item))).collect();
    let prompt = format!(
        "Which of these items match: {wanted}\nAnswer with only a JSON array of their numbers, best match first (an empty array if none match).\n\n{}",
        numbered.join("\n")
    );
    let (answer, model) = complete(ask(cfg, prompt, false, Vec::new()))?;
    let mut kept: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for n in json_in(&answer)?.as_array().into_iter().flatten() {
        let Some(index) = n.as_f64().filter(|_| !n.is_boolean()).map(|f| f.trunc() as i64) else { continue };
        if (0..items.len() as i64).contains(&index) && seen.insert(index) {
            kept.push(items[index as usize].clone());
        }
    }
    let first = kept.first().cloned().unwrap_or(Value::Null);
    let count = kept.len();
    Ok(done(json!({"list": kept, "item": first, "count": count}), json!({"model": model})))
}

fn origin_text_node(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path, complete: &mut Complete) -> Result<Fields, String> {
    let wanted = Some(model_text(inputs, "instruction")).filter(|w| !w.is_empty()).unwrap_or_else(|| text(cfg.get("instruction")).trim().to_string());
    if wanted.is_empty() {
        return Err("Say where the origin goes, like: bottom centre, or the back left corner.".into());
    }
    let prompt = format!(
        "A 3D model is Y-up: X is left (min) to right (max), Y is bottom (min) to top (max), Z is back (min) to front (max). Where should its origin go: {wanted}\nAnswer with only JSON like {{\"x\": \"center\", \"y\": \"min\", \"z\": \"center\"}}; each one of min, center, max, mass, keep."
    );
    let (answer, model) = complete(ask(cfg, prompt, false, Vec::new()))?;
    let Value::Object(picks) = json_in(&answer)? else { return Err("The model's answer wasn't origin choices.".into()) };
    let choice: Fields = ["x", "y", "z"].iter().map(|a| (a.to_string(), json!(picks.get(*a).filter(|v| super::super::expr::truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_else(|| "keep".into()).to_lowercase()))).collect();
    let mesh: Fields = [("mesh".to_string(), inputs.get("mesh").cloned().unwrap_or(Value::Null))].into_iter().collect();
    let mut step = glb::set_origin(&choice, &mesh, folder, data_dir)?;
    if let Some(Value::Object(result)) = step.get_mut("result") {
        result.insert("model".into(), json!(model));
    }
    Ok(step)
}

fn auto_scale_node(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path, complete: &mut Complete) -> Result<Fields, String> {
    let mesh = inputs.get("mesh").cloned().unwrap_or(Value::Null);
    let path = path_of(&mesh);
    let only: Fields = [("mesh".to_string(), mesh.clone())].into_iter().collect();
    // `glbops._open`'s checks, then the box.
    glb::run("mesh.info", &Fields::new(), &only, folder, data_dir).unwrap_or(Ok(Fields::new()))?;
    let (gltf, binary) = glb::read(Path::new(&path))?;
    let (lo, hi, _) = glb::bounds(&gltf, &binary, false)?;
    let size = [0, 1, 2].map(|i| ((hi[i] - lo[i]) * 1e4).round() / 1e4);
    let stem = Path::new(&path).file_stem().map(|s| s.to_string_lossy().replace(['_', '-'], " ")).unwrap_or_default();
    let what = Some(model_text(inputs, "description")).filter(|w| !w.is_empty()).unwrap_or(stem);
    let show = |v: f64| crate::store::pyjson::pystr(&json!(v));
    let prompt = format!(
        "A 3D model of: {what}. Its width : height : depth are {} : {} : {} (Y is up). How tall is this object in the real world, in meters? Answer with only JSON like {{\"height_m\": 1.2}}.",
        show(size[0]), show(size[1]), show(size[2])
    );
    let (answer, model) = complete(ask(cfg, prompt, false, Vec::new()))?;
    let height = json_in(&answer).ok().and_then(|p| p.get("height_m").filter(|h| h.is_number()).and_then(Value::as_f64));
    let Some(height) = height.filter(|h| (0.001..=10000.0).contains(h)) else {
        return Err("The model didn't give a sensible height; describe the object in What it is.".into());
    };
    let fit_in: Fields = [("mesh".to_string(), mesh), ("height".to_string(), json!(height))].into_iter().collect();
    let fitted = glb::fit_box(&Fields::new(), &fit_in, &folder.join("fit"), data_dir)?;
    let center: Fields = [("x", "center"), ("y", "min"), ("z", "center")].iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
    let moved_in: Fields = [("mesh".to_string(), fitted["outputs"]["mesh"].clone())].into_iter().collect();
    let placed = glb::set_origin(&center, &moved_in, folder, data_dir)?;
    Ok(done(json!({"mesh": placed["outputs"]["mesh"], "height": height}), json!({"model": model, "height_m": height, "object": what})))
}

/// One model step, or None when `ntype` isn't one.
pub fn run(ntype: &str, cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path, complete: &mut Complete) -> Option<Result<Fields, String>> {
    Some(match ntype {
        "llm.ask" => ask_node(cfg, inputs, complete),
        "llm.vision" => vision_node(cfg, inputs, complete),
        "llm.extract" => extract_node(cfg, inputs, complete),
        "llm.translate" => translate_node(cfg, inputs, complete),
        "llm.pick" => pick_node(cfg, inputs, complete),
        "mesh.origin_text" => origin_text_node(cfg, inputs, folder, data_dir, complete),
        "mesh.auto_scale" => auto_scale_node(cfg, inputs, folder, data_dir, complete),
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
    fn answers_become_outputs() {
        assert_eq!(json_in("```json\n{\"a\": 1}\n```").unwrap(), json!({"a": 1}));
        assert_eq!(json_in("Sure: [2, 0] ok").unwrap(), json!([2, 0]));
        assert!(json_in("no").is_err());
        let mut asked = Vec::new();
        let mut fake = |a: Ask| -> Result<(String, String), String> {
            asked.push(a.prompt);
            Ok(("[2, 0, 2, 9]".into(), "m".into()))
        };
        let got = run("llm.pick", &Fields::new(), &f(json!({"list": ["a", "b", "c"], "prompt": "vowels"})), Path::new("."), Path::new("."), &mut fake).unwrap().unwrap();
        assert_eq!(got["outputs"], json!({"list": ["c", "a"], "item": "c", "count": 2}));
        let mut fake = |_a: Ask| -> Result<(String, String), String> { Ok(("{\"name\": \"Bo\"}".into(), "m".into())) };
        let got = run("llm.extract", &f(json!({"names": ["name", "age"]})), &f(json!({"text": "Bo"})), Path::new("."), Path::new("."), &mut fake).unwrap().unwrap();
        assert_eq!(got["outputs"], json!({"name": "Bo", "age": null, "data": {"name": "Bo", "age": null}}));
        assert!(asked[0].starts_with("Which of these items match: vowels"));
    }
}
