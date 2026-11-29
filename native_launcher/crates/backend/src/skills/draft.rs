//! One-shot AI drafts for the Skills studio (`skill_pack_draft.py`): a whole new pack
//! (SKILL.md + references/*.md), or one more reference file for a pack.
//!
//! Panel methods: `draft_skill_pack`, `draft_subskill`. The model call is the plugin
//! host's `complete` op: the gateways (the providers' clients) are Store plugins.
//! ponytail: the gateway picks the provider from the model, so `provider` is not sent and
//! Python's "Could not determine provider for model" never shows.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::{authoring, catalog, on_pass, text_arg};
use crate::api::{Api, Method, Reach};
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

const SYSTEM: &str = r##"You design Agent Skills packs for UEFN-Ducky (Fortnite UEFN AI assistant).

Layout on disk:
- SKILL.md — core operator guidance (frontmatter: name, description, metadata.label, metadata.version)
- references/<id>.md — optional subskills (frontmatter: description, metadata.label, metadata.default_enabled)

Return ONLY valid JSON (no markdown fences, no commentary) matching:
{
  "label": "Human pack name",
  "description": "One-line summary for frontmatter",
  "core_markdown": "# Title\\n\\nMarkdown body for SKILL.md (no frontmatter in this field)",
  "files": [
    {
      "id": "snake_case_id",
      "label": "Human file label",
      "description": "One-line subskill description",
      "markdown": "# Title\\n\\nMarkdown body (no frontmatter)"
    }
  ]
}

Rules:
- 1–4 reference files; split topics that agents load on demand
- ids: lowercase snake_case, a-z0-9_, max 48 chars, start with a letter
- core_markdown: actionable rules the agent follows every turn when pack is enabled
- reference files: deeper guides (troubleshooting, workflows, examples)
- Write concise, operator-focused markdown — not essays
"##;

const SUBSKILL_SYSTEM: &str = r##"You write a single reference subskill file for an Agent Skills pack (UEFN-Ducky).

Return ONLY valid JSON (no markdown fences, no commentary) matching:
{
  "id": "snake_case_id",
  "label": "Human file label",
  "description": "One-line subskill description",
  "markdown": "# Title\\n\\nMarkdown body (no frontmatter)"
}

Rules:
- id: lowercase snake_case, a-z0-9_, max 48 chars, start with a letter
- markdown: actionable operator guidance — not an essay
- Do not duplicate SKILL.md; go deeper on the requested topic
"##;

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([
        ("draft_skill_pack", Method { run: |api, args| Box::pin(draft_skill_pack(api, args)), reach: Reach::Anyone }),
        ("draft_subskill", Method { run: |api, args| Box::pin(draft_subskill(api, args)), reach: Reach::Anyone }),
    ])
}

/// `str(value or "")`.
fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

fn first(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

static OPEN_FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^```(?:json)?\s*").expect("fence"));
static CLOSE_FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*```\s*$").expect("fence"));
static NOT_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9_]").expect("id"));
static UNDERSCORES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"_+").expect("id"));

fn strip_json_fences(text: &str) -> String {
    let mut raw = text.trim().to_string();
    if raw.starts_with("```") {
        raw = OPEN_FENCE.replace(&raw, "").into_owned();
        raw = CLOSE_FENCE.replace(&raw, "").into_owned();
    }
    raw.trim().to_string()
}

/// `_normalize_file`: a reference file's id made safe, and every field filled in.
fn normalize_file(entry: &Fields) -> Value {
    let get = |k: &str| entry.get(k).map(s).unwrap_or_default();
    let fid = NOT_ID.replace_all(get("id").to_lowercase().trim(), "_").into_owned();
    let mut fid = first(UNDERSCORES.replace_all(&fid, "_").trim_matches('_'), 48);
    if !fid.chars().next().is_some_and(char::is_alphabetic) {
        fid = first(&NOT_ID.replace_all(&get("label").trim().to_lowercase(), "_"), 48);
        if fid.is_empty() {
            fid = "reference".into();
        }
        if !fid.chars().next().is_some_and(char::is_alphabetic) {
            fid = first(&format!("ref_{fid}"), 48);
        }
    }
    let label = match get("label") {
        l if l.is_empty() => authoring::title(&fid.replace('_', " ")),
        l => l,
    }
    .trim()
    .to_string();
    let desc = Some(get("description")).filter(|d| !d.is_empty()).unwrap_or_else(|| label.clone()).trim().to_string();
    let mut md = Some(get("markdown")).filter(|m| !m.is_empty()).unwrap_or_else(|| format!("# {label}\n")).trim().to_string();
    if !md.starts_with('#') {
        md = format!("# {label}\n\n{md}");
    }
    json!({"id": fid, "label": label, "description": desc, "markdown": md})
}

/// The model's answer as a JSON object, or the error the panel shows.
fn object(text: &str) -> Result<Fields, String> {
    match serde_json::from_str::<Value>(&strip_json_fences(text)) {
        // ponytail: serde's wording of a bad JSON, not Python's json module's.
        Err(e) => Err(format!("Invalid JSON from model: {e}")),
        Ok(Value::Object(data)) => Ok(data),
        Ok(_) => Err("Draft must be a JSON object".into()),
    }
}

/// `_parse_draft`.
pub fn parse_draft(text: &str) -> Result<Value, String> {
    let data = object(text)?;
    let get = |k: &str| data.get(k).map(s).unwrap_or_default();
    let label = get("label").trim().to_string();
    if label.is_empty() {
        return Err("Draft missing label".into());
    }
    let description = Some(get("description")).filter(|d| !d.is_empty()).unwrap_or_else(|| label.clone()).trim().to_string();
    let mut core = get("core_markdown").trim().to_string();
    if core.is_empty() {
        core = format!("# {label}\n\n{description}\n");
    } else if !core.starts_with('#') {
        core = format!("# {label}\n\n{core}");
    }
    let files: Vec<Value> = data.get("files").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object).map(normalize_file).collect();
    Ok(json!({"label": label, "description": description, "core_markdown": core, "files": files}))
}

/// `_parse_subskill_draft`.
pub fn parse_subskill_draft(text: &str, fallback_label: &str) -> Result<Value, String> {
    let mut data = object(text)?;
    if !data.get("label").is_some_and(truthy) {
        data.insert("label".into(), json!(fallback_label));
    }
    Ok(normalize_file(&data))
}

/// One completion through the plugin host; the text, or the error to show.
async fn complete(model: &str, system: &str, user: &str) -> Result<String, String> {
    let pool = crate::plugins::pool().ok_or("Generation failed")?;
    let fields = json!({"model": model, "system": system, "prompt": user});
    let out = pool.for_plugin("").call("complete", fields, Duration::from_secs(120)).await?;
    if out.get("ok") != Some(&Value::Bool(true)) {
        return Err(Some(s(&out["error"])).filter(|e| !e.is_empty()).unwrap_or_else(|| "Generation failed".into()));
    }
    let text = s(&out["text"]);
    if text.trim().is_empty() {
        return Err("Model returned empty response".into());
    }
    Ok(text)
}

fn answer(done: Result<Value, String>) -> Value {
    match done {
        Ok(draft) => json!({"ok": true, "draft": draft}),
        Err(error) => json!({"ok": false, "error": if error.is_empty() { "Generation failed".to_string() } else { error }}),
    }
}

fn refused(error: &str) -> Result<Value, String> {
    Ok(json!({"ok": false, "error": error}))
}

/// A full skill pack draft from a natural-language description.
pub async fn draft_skill_pack(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let desc = text_arg(&args, "description").trim().to_string();
    if desc.is_empty() {
        return refused("Description is required");
    }
    let model = text_arg(&args, "model").trim().to_string();
    if model.is_empty() {
        return refused("Model is required");
    }
    let user = format!("Create a skill pack that teaches the agent:\n\n{desc}");
    let raw = complete(&model, SYSTEM, &user).await;
    Ok(answer(raw.and_then(|raw| parse_draft(&raw))))
}

/// The prompt for one more reference file of `info` (a pack's files).
fn subskill_prompt(info: &Fields, pid: &str, file_label: &str, topic: &str) -> String {
    let files: Vec<&Value> = info.get("files").and_then(Value::as_array).into_iter().flatten().collect();
    let core = files.iter().find(|f| f["id"] == "core").map(|f| s(&f["text"])).unwrap_or_default();
    let existing: Vec<String> = files.iter().filter(|f| f["id"] != "core").map(|f| if truthy(&f["label"]) { s(&f["label"]) } else { s(&f["id"]) }).collect();
    let pack = Some(s(&info["label"])).filter(|l| !l.is_empty()).unwrap_or_else(|| pid.to_string());
    let existing = Some(existing.join(", ")).filter(|e| !e.is_empty()).unwrap_or_else(|| "(none)".into());
    let excerpt = Some(first(&core, 4000)).filter(|c| !c.is_empty()).unwrap_or_else(|| "(empty)".into());
    format!(
        "Pack: {pack}\nPack description: {}\n\nExisting reference files: {existing}\n\nSKILL.md excerpt:\n{excerpt}\n\nCreate a new reference subskill:\n- Human label: {file_label}\n- Topic / what it should cover:\n{topic}\n",
        s(&info["description"])
    )
}

/// One reference/*.md draft for an existing pack.
pub async fn draft_subskill(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let [pid, file_label, topic, model] = ["pack_id", "label", "description", "model"].map(|k| text_arg(&args, k).trim().to_string());
    for (value, error) in [(&pid, "Pack id is required"), (&file_label, "File label is required"), (&topic, "Description is required"), (&model, "Model is required")] {
        if value.is_empty() {
            return refused(error);
        }
    }
    let asked = pid.clone();
    // ponytail: every refusal reads as a missing pack, as Python's FileNotFoundError does.
    let Ok(info) = on_pass(&api, move |pass| catalog::get_skill_pack_files(pass, &asked)).await? else {
        return refused(&format!("Pack not found: {pid}"));
    };
    let user = subskill_prompt(&info, &pid, &file_label, &topic);
    let raw = complete(&model, SUBSKILL_SYSTEM, &user).await;
    Ok(answer(raw.and_then(|raw| parse_subskill_draft(&raw, &file_label))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_made_safe() {
        let file = |v: Value| normalize_file(v.as_object().unwrap());
        assert_eq!(file(json!({"id": "Team Play!!"}))["id"], "team_play");
        assert_eq!(file(json!({"id": "9lives", "label": "9 Lives"}))["id"], "ref_9_lives");
        assert_eq!(file(json!({}))["id"], "reference");
        assert_eq!(file(json!({"id": "a_b"}))["label"], "A B");
        assert_eq!(file(json!({"id": "x", "markdown": "body"}))["markdown"], "# X\n\nbody");
    }

    #[test]
    fn drafts_parse_from_fenced_json() {
        let draft = parse_draft("```json\n{\"label\": \"Pack\", \"files\": [{\"id\": \"one\"}, 3]}\n```").unwrap();
        assert_eq!(draft["core_markdown"], "# Pack\n\nPack\n");
        assert_eq!(draft["files"].as_array().unwrap().len(), 1);
        assert_eq!(parse_draft("[]").unwrap_err(), "Draft must be a JSON object");
        assert_eq!(parse_draft("{}").unwrap_err(), "Draft missing label");
        assert_eq!(parse_subskill_draft("{\"id\": \"t\"}", "Fallback").unwrap()["label"], "Fallback");
    }
}
