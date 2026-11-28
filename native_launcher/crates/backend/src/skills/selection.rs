//! Which packs and sub-skills an agent may use (`backend/skills/selection.py`): a deny-list
//! of packs, and per-pack allowlists of sub-skills. Python keeps the running agent's in
//! context variables; here it is a value the caller passes along.

use std::collections::{BTreeMap, HashSet};

use serde_json::{json, Map, Value};

use super::catalog::subskills;
use super::discovery::normalize_id;
use crate::store::pyjson::{pystr, truthy};

/// `SkillSelection`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Selection {
    pub disabled_packs: Vec<String>,
    /// Missing pack: all its references; present: only those ids (core and always_on
    /// are always readable).
    pub enabled_subskills: BTreeMap<String, Vec<String>>,
}

impl Selection {
    /// `enabled_packs`: every installed pack but the denied ones, in `installed` order.
    pub fn enabled_packs(&self, installed: &[String]) -> Vec<String> {
        installed.iter().filter(|p| !self.disabled_packs.contains(p)).cloned().collect()
    }

    pub fn to_value(&self, installed: &[String]) -> Value {
        json!({"disabled_packs": self.disabled_packs, "enabled_subskills": self.enabled_subskills, "enabled_packs": self.enabled_packs(installed)})
    }
}

fn items(v: Option<&Value>) -> Vec<Value> {
    v.and_then(Value::as_array).cloned().unwrap_or_default()
}

/// `normalize_disabled_packs` / `normalize_enabled_packs`: valid installed ids, once each.
pub fn normalize_packs(ids: Option<&Value>, installed: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in items(ids) {
        if let Some(pid) = normalize_id(&pystr(&raw)) {
            if installed.contains(&pid) && !out.contains(&pid) {
                out.push(pid);
            }
        }
    }
    out
}

/// `normalize_enabled_subskills`.
pub fn normalize_subskills(raw: Option<&Value>) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for (pack, ids) in raw.and_then(Value::as_object).into_iter().flatten() {
        let key = pack.trim().to_string();
        let Some(ids) = ids.as_array().filter(|_| !key.is_empty()) else { continue };
        let mut seen = HashSet::new();
        let cleaned: Vec<String> = ids.iter().filter(|v| truthy(v)).map(|v| pystr(v).trim().to_string()).filter(|s| !s.is_empty() && seen.insert(s.clone())).collect();
        out.insert(key, cleaned);
    }
    out
}

/// `merge_selection`: a legacy allowlist of packs becomes the deny-list of the rest.
pub fn merge(enabled_packs: Option<&Value>, enabled_subskills: Option<&Value>, disabled_packs: Option<&Value>, installed: &[String]) -> Selection {
    let disabled = match (disabled_packs.filter(|v| !v.is_null()), enabled_packs.filter(|v| !v.is_null())) {
        (None, Some(enabled)) => {
            let allowed = normalize_packs(Some(enabled), installed);
            let mut rest: Vec<String> = installed.iter().filter(|p| !allowed.contains(p)).cloned().collect();
            rest.sort();
            Some(Value::from(rest))
        }
        (given, _) => given.cloned(),
    };
    Selection { disabled_packs: normalize_packs(disabled.as_ref(), installed), enabled_subskills: normalize_subskills(enabled_subskills) }
}

/// `resolve_conversation_selection`: the chat's own deny-list, else the default one
/// (`default_disabled_packs` in the settings) with the chat's sub-skill allowlists.
pub fn for_conversation(conv: &Map<String, Value>, settings: &Map<String, Value>, installed: &[String]) -> Selection {
    let subs = conv.get("enabled_subskills").filter(|v| v.is_object());
    if let Some(disabled) = conv.get("disabled_packs").filter(|v| !v.is_null()) {
        return Selection { disabled_packs: normalize_packs(Some(disabled), installed), enabled_subskills: normalize_subskills(subs) };
    }
    let mut base = Selection { disabled_packs: normalize_packs(settings.get("default_disabled_packs"), installed), ..Selection::default() };
    if subs.and_then(Value::as_object).is_some_and(|m| !m.is_empty()) {
        base.enabled_subskills = normalize_subskills(subs);
    }
    base
}

/// `default_subskills_for_pack`: the root sub-skills that are always on or on by default.
pub fn default_subskills_for_pack(manifest: &Map<String, Value>) -> Vec<String> {
    subskills(manifest)
        .into_iter()
        .filter(|s| s.get("parent_id").is_none_or(|p| p.is_null() || p.as_str() == Some("")))
        .filter(|s| s.get("always_on").is_some_and(truthy) || s.get("default_enabled").is_some_and(truthy))
        .map(|s| s.get("id").map(pystr).unwrap_or_default())
        .filter(|id| !id.is_empty())
        .collect()
}

/// `_subskill_allowed`: core and always_on always; else the pack's allowlist, if it has one.
pub fn subskill_allowed(allow: Option<&BTreeMap<String, Vec<String>>>, pack_id: &str, sub: &Map<String, Value>) -> bool {
    let sid = sub.get("id").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
    if sid.is_empty() {
        return false;
    }
    if sub.get("always_on").is_some_and(truthy) || sid == super::discovery::CORE_ID {
        return true;
    }
    match allow.and_then(|a| a.get(pack_id)) {
        None => true,
        Some(ids) => ids.contains(&sid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_allowlists_become_deny_lists() {
        let installed: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        let sel = merge(Some(&json!(["b", "B ", "zz"])), Some(&json!({" a ": ["x", "x", ""], "": ["y"], "b": "no"})), None, &installed);
        assert_eq!(sel.disabled_packs, vec!["a", "c"]);
        assert_eq!(sel.enabled_subskills, BTreeMap::from([("a".to_string(), vec!["x".to_string()])]));
        assert_eq!(sel.enabled_packs(&installed), vec!["b"]);
    }
}
