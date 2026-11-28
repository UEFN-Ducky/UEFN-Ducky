//! Saved workflows for a task the person asked for, and the templates that do most of it
//! (`backend/automations/finder.py`): plain word matching over names, descriptions, folders,
//! categories and a template's kinds of node, with a few synonyms.

use std::collections::HashSet;

use serde_json::{json, Value};

use super::graph::text;
use crate::store::pyjson::truthy;

const STOP: &str = "a an the and or to of for in on into with from by me my i you your it this that please make do can could would \
                    want need fix put get use run build create add set help new some all just like using";

const SYNONYMS: [(&str, &str); 28] = [
    ("image", "picture"), ("img", "picture"), ("photo", "picture"), ("pic", "picture"), ("png", "picture"), ("sprite", "picture"), ("texture", "picture"),
    ("mesh", "3d"), ("model", "3d"), ("prop", "3d"), ("glb", "3d"), ("fbx", "3d"), ("asset", "3d"),
    ("rig", "character"), ("rigged", "character"), ("animate", "animation"), ("anim", "animation"), ("anims", "animation"), ("animations", "animation"),
    ("playtest", "test"), ("testing", "test"), ("tests", "test"),
    ("doc", "pdf"), ("document", "pdf"),
    ("bg", "background"),
    ("uefn", "uefn"), ("fortnite", "uefn"), ("island", "uefn"),
];

fn synonym(word: &str) -> Option<&'static str> {
    SYNONYMS.iter().find(|(from, _)| *from == word).map(|(_, to)| *to)
}

/// `words`: the task's words, lowercased, plural `s` dropped, synonyms folded, stop words out.
pub fn words(text: &str) -> Vec<String> {
    let stop: HashSet<&str> = STOP.split_whitespace().collect();
    let mut out: Vec<String> = Vec::new();
    for raw in text.to_lowercase().split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit())).filter(|w| !w.is_empty()) {
        let trimmed = if raw.len() > 3 && raw.ends_with('s') && !raw.ends_with("ss") { &raw[..raw.len() - 1] } else { raw };
        let word = synonym(raw).or_else(|| synonym(trimmed)).unwrap_or(trimmed).to_string();
        if !stop.contains(word.as_str()) && !out.contains(&word) {
            out.push(word);
        }
    }
    out
}

fn node_words(graph: &Value) -> String {
    graph["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| n.is_object())
        .map(|n| format!("{} {}", text(n.get("type")), text(n.get("label"))).replace(['.', '_'], " "))
        .collect::<Vec<_>>()
        .join(" ")
}

fn template_words(row: &Value) -> String {
    match row.get("bundle").filter(|b| b.is_object()) {
        Some(bundle) => bundle["workflows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|w| w.is_object())
            .map(|w| format!("{} {}", text(w.get("name")), node_words(&w["graph"])))
            .collect::<Vec<_>>()
            .join(" "),
        None => node_words(&row["graph"]),
    }
}

type Fields = Vec<(String, f64)>;

fn score(task: &[String], fields: &Fields, rarity: &[(String, f64)]) -> (f64, Vec<String>) {
    let (mut score, mut hits) = (0.0, Vec::new());
    for (text, weight) in fields {
        let have: HashSet<String> = words(text).into_iter().collect();
        for word in task.iter().filter(|w| have.contains(*w)) {
            score += weight * rarity.iter().find(|(w, _)| w == word).map_or(1.0, |(_, r)| *r);
            if !hits.contains(word) {
                hits.push(word.clone());
            }
        }
    }
    (score, hits)
}

/// `str(row.get(key) or "")`.
fn field(row: &Value, key: &str) -> String {
    row.get(key).filter(|v| truthy(v)).map(|v| text(Some(v))).unwrap_or_default()
}

/// `find`: the saved workflows (list rows) and templates that fit `task`, best first.
pub fn find(task: &str, workflows: &[Value], templates: &[Value], limit: usize) -> Value {
    let want = words(task);
    if want.is_empty() {
        return json!({"workflows": [], "templates": [], "words": []});
    }
    let wf_fields: Vec<Fields> = workflows
        .iter()
        .map(|row| vec![(field(row, "name"), 3.0), (field(row, "description"), 1.0), (field(row, "folder"), 2.0), (field(&row["trigger"], "label"), 1.0)])
        .collect();
    let tpl_fields: Vec<Fields> = templates
        .iter()
        .map(|row| vec![(field(row, "name"), 3.0), (field(row, "description"), 1.0), (field(row, "category"), 2.0), (template_words(row), 1.0)])
        .collect();
    let seen: Vec<HashSet<String>> = wf_fields.iter().chain(&tpl_fields).map(|f| words(&f.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(" ")).into_iter().collect()).collect();
    let total = seen.len().max(1) as f64;
    let rarity: Vec<(String, f64)> = want.iter().map(|w| (w.clone(), 1.0 + (total / seen.iter().filter(|s| s.contains(w)).count().max(1) as f64).ln())).collect();
    let need = want.len().div_ceil(2).max(1);
    let ranked = |rows: &[Value], fields: &[Fields]| {
        let mut found: Vec<(f64, Vec<String>, Value)> = rows
            .iter()
            .zip(fields)
            .map(|(row, f)| {
                let (s, hits) = score(&want, f, &rarity);
                (s, hits, row.clone())
            })
            .filter(|(s, hits, _)| *s != 0.0 && hits.len() >= need)
            .collect();
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        found.truncate(limit);
        found
    };
    let saved: Vec<Value> = ranked(workflows, &wf_fields)
        .into_iter()
        .map(|(_, hits, row)| {
            let owner = row["owner"].get("label").filter(|l| truthy(l)).map(|l| text(Some(l))).unwrap_or_else(|| "Local".into());
            json!({"id": row.get("id"), "name": row.get("name"), "description": field(&row, "description"), "folder": field(&row, "folder"),
                   "owner": owner, "enabled": row.get("enabled").cloned().unwrap_or(json!(true)), "matched": hits})
        })
        .collect();
    let made: Vec<Value> = ranked(templates, &tpl_fields)
        .into_iter()
        .map(|(_, hits, row)| {
            let or = |key: &str, default: Value| row.get(key).filter(|v| truthy(v)).cloned().unwrap_or(default);
            json!({"id": row.get("id"), "name": row.get("name"), "category": field(&row, "category"), "shape": or("shape", json!("workflow")),
                   "workflow_count": or("workflow_count", json!(1)), "description": field(&row, "description"),
                   "ready": row.get("ready").cloned().unwrap_or(json!(true)), "missing_plugins": or("missing_plugins", json!([])), "matched": hits})
        })
        .collect();
    json!({"words": want, "workflows": saved, "templates": made})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_fold_plurals_synonyms_and_stop_words() {
        assert_eq!(words("Make me a 3D Model from photos, please"), ["3d", "picture"]);
        assert_eq!(words("glass tests"), ["glass", "test"]);
    }

    #[test]
    fn the_best_match_comes_first_and_half_the_words_must_hit() {
        let rows = vec![json!({"id": "a", "name": "Picture maker", "description": "", "folder": ""}), json!({"id": "b", "name": "Mesh to picture", "folder": "3D"})];
        let found = find("picture to 3D mesh", &rows, &[], 6);
        assert_eq!(found["words"], json!(["picture", "3d"]));
        assert_eq!(found["workflows"][0]["id"], "b");
        assert_eq!(found["workflows"].as_array().map(Vec::len), Some(2));
        assert_eq!(find("the a", &rows, &[], 6)["workflows"], json!([]));
    }
}
