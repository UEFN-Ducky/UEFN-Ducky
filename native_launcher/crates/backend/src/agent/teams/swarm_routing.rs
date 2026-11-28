//! Swarm routing (`frontend/swarm_routing.py`): which template (ducky profile) and which model
//! each job gets, and how a detail level reshapes the request's jobs. Pure functions; nothing
//! here starts a chat.
//!
//! A job's model: the person's pick in Settings (`swarm_job_models`), else the template
//! profile's own model, else the kind's suggested model, else the lead's own model.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::store::pyjson::{pystr, truthy};

const FALLBACK_KIND: &str = "developer";
const FALLBACK_PROFILE: &str = "developer";
const MIN_DETAIL: i64 = 1;
const MAX_DETAIL: i64 = 4;

pub(super) struct JobKind {
    pub kind: &'static str,
    keywords: &'static [&'static str],
    pub profile_id: &'static str,
    /// Suggested model for this kind; the person changes it per kind in Settings.
    pub model: &'static str,
}

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";

macro_rules! kinds {
    ($(($kind:literal, [$($kw:literal),*], $profile:literal, $model:expr),)*) => {
        &[$(JobKind { kind: $kind, keywords: &[$($kw),*], profile_id: $profile, model: $model },)*]
    };
}

pub(super) static JOB_KINDS: &[JobKind] = kinds![
    ("narrative", ["narrative", "story", "dialogue", "quest", "lore", "character arc"], "developer", OPUS),
    ("research", ["research", "investigate", "survey", "compare", "benchmark"], "developer", SONNET),
    ("concept", ["concept", "art direction", "moodboard", "style guide", "art style"], "developer", SONNET),
    ("modeling", ["modeling", "modelling", "mesh", "blender", "sculpt", "prop", "3d"], "3d-modeler", SONNET),
    ("material", ["texture", "material", "shader"], "material-artist", SONNET),
    ("verse", ["verse", "gameplay", "device", "game logic", "logic"], "verse-coder", OPUS),
    ("ui", ["ui", "hud", "widget", "umg", "menu"], "ui-engineer", SONNET),
    ("level", ["level", "layout", "blockout", "map"], "level-designer", SONNET),
    ("npc", ["npc", "creature", "enemy", "enemies"], "npc-author", SONNET),
    ("vfx", ["vfx", "niagara", "particle", "effect"], "niagara-vfx", SONNET),
    ("sound", ["sound", "audio", "music", "sfx"], "sound-designer", SONNET),
    ("rig", ["rig", "rigging", "skeleton", "skin weights"], "rigging-artist", SONNET),
    ("animation", ["animation", "animate", "anim"], "animation-artist", SONNET),
    ("video", ["video", "trailer", "editing", "footage", "montage"], "developer", SONNET),
    ("writing", ["writing", "docs", "documentation", "readme", "patch notes", "copy"], "developer", SONNET),
    ("test", ["test", "qa", "playtest", "tester"], "tester", SONNET),
    ("review", ["review", "reviewer", "audit"], "reviewer", OPUS),
    ("app", ["app", "python", "backend", "frontend", "api", "sqlite", "database", "migration", "typescript", "server", "script"], "developer", OPUS),
];

/// One regex per keyword, per row: the words with `\s+` between, an optional
/// `s|es|ing|ed`, and no letter or digit on either side (Python's lookarounds, spelled as
/// edge-or-other-char since the regex crate has none).
static PATTERNS: LazyLock<Vec<Vec<Regex>>> = LazyLock::new(|| {
    JOB_KINDS
        .iter()
        .map(|row| {
            row.keywords
                .iter()
                .map(|kw| {
                    let words = kw.split_whitespace().map(regex::escape).collect::<Vec<_>>().join(r"\s+");
                    Regex::new(&format!(r"(?:^|[^a-z0-9]){words}(?:s|es|ing|ed)?(?:[^a-z0-9]|$)")).expect("keyword")
                })
                .collect()
        })
        .collect()
});

pub(super) fn job_kind(kind: &str) -> Option<&'static JobKind> {
    let key = kind.trim().to_lowercase();
    JOB_KINDS.iter().find(|row| row.kind == key)
}

/// The row with the most keyword hits (the job's name, before ':', counts double); ties go to
/// the earlier row.
fn match_kind(text: &str) -> Option<(&'static JobKind, Vec<&'static str>)> {
    let low = text.to_lowercase();
    let name = low.split_once(':').map(|(name, _)| name).unwrap_or("");
    let mut best: Option<(&JobKind, Vec<&str>)> = None;
    let mut best_score = 0;
    for (row, patterns) in JOB_KINDS.iter().zip(PATTERNS.iter()) {
        let pairs = row.keywords.iter().zip(patterns);
        let hits: Vec<&str> = pairs.clone().filter(|(_, pat)| pat.is_match(&low)).map(|(kw, _)| *kw).collect();
        if hits.is_empty() {
            continue;
        }
        let score = hits.len() + pairs.filter(|(_, pat)| !name.is_empty() && pat.is_match(name)).count();
        if score > best_score {
            (best, best_score) = (Some((row, hits)), score);
        }
    }
    best
}

fn profile_model(profile: Option<&Value>) -> String {
    let favs = profile.map(|p| &p["favorite_models"]).and_then(Value::as_array);
    favs.into_iter().flatten().map(|m| pystr(m).trim().to_string()).find(|m| !m.is_empty()).unwrap_or_default()
}

/// The model a job of `kind` runs on: `swarm_job_models[kind]`, else the template profile's
/// own model, else ''.
// ponytail: Python also drops a pick on a pay-per-token key agents may not use
// (`_agent_may_use`); the model catalog that knows the keys is the plugin host's, not here
// yet, so the seat's own spawn refuses it instead.
fn job_model(kind: &str, profile: Option<&Value>, picks: &Value) -> String {
    let pick = picks.get(kind.trim().to_lowercase()).filter(|v| truthy(v)).map(|v| pystr(v).trim().to_string()).unwrap_or_default();
    if pick.is_empty() { profile_model(profile) } else { pick }
}

/// Route one job (its name and task) to `{kind, profile_id, model, why}`.
///
/// An explicit `kind` wins, else keyword match on `text`, else 'developer'. A kind with no
/// specialist profile runs on Developer and keeps its own name and model. `profiles` (the
/// available ducky profiles) lets a missing specialist fall back to Developer; `picks` is
/// Settings' `swarm_job_models` (None: no settings, as Python's `settings=None`).
// ponytail: Python's `can_run` swaps a suggested model this PC can't run for `lead_model`;
// without the catalog every suggested model counts as runnable, so `lead_model` only fills a
// kind with no suggestion. Add the check when the model catalog is Rust's.
pub(super) fn route(text: &str, kind: &str, picks: Option<&Value>, profiles: Option<&[Value]>, lead_model: &str) -> Value {
    let explicit = kind.trim().to_lowercase();
    let (row, mut why) = if explicit.is_empty() {
        match match_kind(text) {
            Some((row, hits)) => (Some(row), format!("matched {}", hits.iter().map(|h| format!("'{h}'")).collect::<Vec<_>>().join(", "))),
            None => (None, "no job kind matched: Developer runs it".to_string()),
        }
    } else {
        let row = job_kind(&explicit);
        let mut why = format!("kind '{explicit}' was given");
        if row.is_none() {
            why += " (no table row: Developer runs it)";
        }
        (row, why)
    };
    let out_kind = row.map(|r| r.kind.to_string()).unwrap_or_else(|| if explicit.is_empty() { FALLBACK_KIND.to_string() } else { explicit.clone() });
    let mut profile_id = row.map_or(FALLBACK_PROFILE, |r| r.profile_id).to_string();
    let find = |id: &str| profiles.and_then(|all| all.iter().find(|p| pystr(&p["id"]) == id));
    if profiles.is_some() && find(&profile_id).is_none() {
        why += &format!("; profile '{profile_id}' is not available, Developer runs it");
        profile_id = FALLBACK_PROFILE.to_string();
    }
    let profile = find(&profile_id);
    let mut model = match picks {
        Some(picks) => job_model(&out_kind, profile, picks),
        None => profile_model(profile),
    };
    if model.is_empty() {
        model = row.map(|r| r.model.to_string()).unwrap_or_default();
        if model.is_empty() && picks.is_some() {
            model = lead_model.to_string();
        }
    }
    json!({"kind": out_kind, "profile_id": profile_id, "model": model, "why": why})
}

// --------------------------------------------------------------------------- detail level
// The jobs always come from the person's request; the detail level only reshapes them:
// 1 merges each area into one job, 2 keeps them, 3 splits a kind into its parts, 4 also makes
// each split job a sub-group whose parts are its members.

/// Other names people and leads use for a kind in [`JOB_KINDS`].
const KIND_ALIASES: &[(&str, &str)] = &[("texture", "material"), ("rigging", "rig"), ("gameplay", "verse"), ("tests", "test"), ("qa", "test")];

pub(super) const AREAS: &[(&str, &[&str])] = &[
    ("Art", &["modeling", "texture", "rigging", "animation", "vfx"]),
    ("Code", &["verse", "ui", "gameplay"]),
    ("Story", &["narrative", "writing"]),
    ("World", &["level", "npc", "sound"]),
    ("Check", &["test", "review"]),
];

const PARTS: &[(&str, &[&str])] = &[
    ("modeling", &["blockout", "hero props", "set dressing"]),
    ("texture", &["materials", "decals"]),
    ("verse", &["systems", "devices"]),
    ("ui", &["HUD", "menus"]),
    ("level", &["layout", "lighting"]),
];

pub(super) fn canonical_kind(kind: &str) -> String {
    let key = kind.trim().to_lowercase();
    KIND_ALIASES.iter().find(|(from, _)| *from == key).map_or(key, |(_, to)| to.to_string())
}

/// The area ('Art', 'Code', …) a job kind belongs to, else ''.
pub(super) fn area_of(kind: &str) -> &'static str {
    let kind = canonical_kind(kind);
    AREAS.iter().find(|(_, kinds)| kinds.iter().any(|k| canonical_kind(k) == kind)).map_or("", |(area, _)| *area)
}

pub(super) fn parts_of(kind: &str) -> &'static [&'static str] {
    let kind = canonical_kind(kind);
    PARTS.iter().find(|(k, _)| canonical_kind(k) == kind).map_or(&[], |(_, parts)| *parts)
}

fn job_kind_of(job: &Map<String, Value>) -> String {
    let kind = canonical_kind(&text(job, "kind"));
    if !kind.is_empty() {
        return kind;
    }
    pystr(&route(&format!("{}: {}", text(job, "name"), text(job, "task")), "", None, None, "")["kind"])
}

fn text(job: &Map<String, Value>, key: &str) -> String {
    job.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn paths(job: &Map<String, Value>) -> Vec<Value> {
    match job.get("paths").filter(|v| truthy(v)) {
        None => vec![],
        Some(Value::Array(items)) => items.iter().map(|p| json!(pystr(p))).collect(),
        Some(one) => vec![json!(pystr(one))],
    }
}

/// One '<Area>' job per area, in the order the areas first appear; jobs of no area stay.
fn merge(jobs: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
    let mut out: Vec<Map<String, Value>> = vec![];
    let mut by_area: Vec<(&str, usize)> = vec![];
    for job in jobs {
        let kind = job_kind_of(&job);
        let area = area_of(&kind);
        if area.is_empty() {
            out.push(job);
            continue;
        }
        let task = format!("{}: {}", text(&job, "name"), text(&job, "task")).trim_matches([':', ' ']).to_string();
        let found = by_area.iter().find(|(a, _)| *a == area).map(|(_, at)| *at);
        let Some(at) = found else {
            let mut merged = job.clone();
            merged.extend([
                ("name".into(), json!(area)),
                ("task".into(), json!(task)),
                ("paths".into(), Value::Array(paths(&job))),
                ("kind".into(), json!(kind)),
                ("kinds".into(), json!([kind])),
                ("area".into(), json!(area)),
            ]);
            by_area.push((area, out.len()));
            out.push(merged);
            continue;
        };
        let merged = &mut out[at];
        let joined = [pystr(&merged["task"]), task].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
        merged.insert("task".into(), json!(joined));
        for p in paths(&job) {
            let list = merged["paths"].as_array_mut().expect("paths");
            if !list.contains(&p) {
                list.push(p);
            }
        }
        let kinds = merged["kinds"].as_array_mut().expect("kinds");
        if !kinds.contains(&json!(kind)) {
            kinds.push(json!(kind));
        }
    }
    out
}

fn title(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars.flat_map(char::to_lowercase)).collect()).unwrap_or_default()
}

fn split(jobs: Vec<Map<String, Value>>, grouped: bool) -> Vec<Map<String, Value>> {
    let mut out = vec![];
    for job in jobs {
        let kind = job_kind_of(&job);
        let parts = parts_of(&kind);
        if parts.is_empty() {
            out.push(job);
            continue;
        }
        let name = job.get("name").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| title(&kind));
        let head = name.split(':').next().unwrap_or("").trim();
        let head = if head.is_empty() { name.as_str() } else { head };
        let task = text(&job, "task");
        for part in parts {
            let mut child = job.clone();
            child.extend([
                ("name".into(), json!(format!("{head}: {part}"))),
                ("task".into(), json!(if task.is_empty() { part.to_string() } else { format!("{part} — {task}") })),
                ("paths".into(), Value::Array(paths(&job))),
                ("part".into(), json!(part)),
                ("parent".into(), json!(name)),
            ]);
            if grouped {
                child.insert("group".into(), json!(name));
            }
            out.push(child);
        }
    }
    out
}

/// Reshape the request's jobs for a detail level (clamped to 1–4): 1 merges an area's jobs
/// into one '<Area>' job (tasks and paths joined), 2 keeps them, 3 makes a job whose kind has
/// parts one job per part ('Modeling: blockout'), 4 is 3 with `group` = the parent's name.
pub(super) fn split_jobs(jobs: &[Value], detail: Option<i64>) -> Vec<Value> {
    let items: Vec<Map<String, Value>> = jobs.iter().map(|j| j.as_object().cloned().unwrap_or_default()).collect();
    let level = detail.unwrap_or(2).clamp(MIN_DETAIL, MAX_DETAIL);
    let out = match level {
        1 => merge(items),
        2 => items,
        _ => split(items, level == 4),
    };
    out.into_iter().map(Value::Object).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_match_whole_words_with_their_suffixes() {
        assert_eq!(route("Build the HUD widgets", "", None, None, "")["kind"], "ui");
        assert_eq!(route("Write tests", "", None, None, "")["kind"], "test");
        assert_eq!(route("the latest thing", "", None, None, "")["kind"], "developer");
        assert_eq!(route("Level: lay out the map and its sound", "", None, None, "")["kind"], "level");
    }

    #[test]
    fn a_missing_profile_falls_back_to_developer_and_settings_pick_the_model() {
        let profiles = [json!({"id": "developer", "favorite_models": ["cursor:composer-2.5"]})];
        let routed = route("verse devices", "", Some(&json!({"verse": "codex:gpt-5"})), Some(&profiles), "");
        assert_eq!(routed["profile_id"], "developer");
        assert_eq!(routed["model"], "codex:gpt-5");
        assert!(pystr(&routed["why"]).contains("'verse-coder' is not available"));
        let routed = route("x", "made-up", Some(&json!({})), Some(&profiles[..0]), "lead:model");
        assert_eq!((routed["kind"].clone(), routed["model"].clone()), (json!("made-up"), json!("lead:model")));
    }

    #[test]
    fn detail_levels_merge_and_split() {
        let jobs = [
            json!({"name": "Modeling", "kind": "modeling", "paths": ["Art/A"]}),
            json!({"name": "Rig", "kind": "rigging", "task": "bones", "paths": ["Art/B"]}),
            json!({"name": "Docs", "kind": "app"}),
        ];
        let one = split_jobs(&jobs, Some(1));
        assert_eq!(one.len(), 2);
        assert_eq!(one[0]["name"], "Art");
        assert_eq!(one[0]["paths"], json!(["Art/A", "Art/B"]));
        assert_eq!(one[0]["kinds"], json!(["modeling", "rig"]));
        assert_eq!(one[0]["task"], "Modeling\nRig: bones");
        let four = split_jobs(&jobs, Some(9));
        assert_eq!(four.len(), 5);
        assert_eq!((four[0]["name"].clone(), four[0]["group"].clone()), (json!("Modeling: blockout"), json!("Modeling")));
        assert_eq!(area_of("texture"), "Art");
    }
}
