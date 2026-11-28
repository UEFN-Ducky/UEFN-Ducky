//! The member hub registry (`group_orchestrator.register_member_hub` / `lookup_member_hub`):
//! while a group turn runs, its member's hub id chain (outer → inner) and author badge, so a
//! question card the member asks shows in those hubs with its badge
//! (`panel_ui.ducky_ask_user`). A member in no group turn adds nothing; the card still waits
//! for a real answer, and a stop or cancel is never one (the question broker's rules).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::{Map, Value};

use crate::store::pyjson::{pystr, truthy};

static HUBS: LazyLock<Mutex<HashMap<String, (Vec<String>, Value)>>> = LazyLock::new(Mutex::default);

fn hubs() -> std::sync::MutexGuard<'static, HashMap<String, (Vec<String>, Value)>> {
    HUBS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A group turn of `member_id` starts: its hub ids (blank ones dropped) and author badge.
pub fn register_member_hub(member_id: &str, group_ids: &[String], author: &Value) {
    let mid = member_id.trim();
    if mid.is_empty() {
        return;
    }
    let ids = group_ids.iter().map(|g| g.trim().to_string()).filter(|g| !g.is_empty()).collect();
    hubs().insert(mid.to_string(), (ids, author.clone()));
}

/// The group turn ended (always, also on an error).
pub fn unregister_member_hub(member_id: &str) {
    hubs().remove(member_id.trim());
}

pub fn lookup_member_hub(member_id: &str) -> Option<(Vec<String>, Value)> {
    let mid = member_id.trim();
    if mid.is_empty() {
        return None;
    }
    hubs().get(mid).cloned()
}

/// `ducky_ask_user`'s card fields for `conv_id`: `group_ids` and `author` from the hub
/// registry, each only when it has something. Call before the lead-chat fields are added.
pub fn member_card(payload: &mut Map<String, Value>, conv_id: &str) {
    let Some((ids, author)) = lookup_member_hub(conv_id) else { return };
    if !ids.is_empty() {
        payload.insert("group_ids".into(), Value::from(ids));
    }
    if truthy(&author) {
        payload.insert("author".into(), author);
    }
}

/// The parity probe: `{register?: {member_id, group_ids, author}, unregister?, conv_id,
/// payload}` → the payload with the hub fields.
pub(super) fn probe(body: &Value) -> Value {
    let reg = &body["register"];
    if reg.is_object() {
        let ids: Vec<String> = reg["group_ids"].as_array().into_iter().flatten().map(pystr).collect();
        register_member_hub(&pystr(&reg["member_id"]), &ids, &reg["author"]);
    }
    let mut payload = body["payload"].as_object().cloned().unwrap_or_default();
    member_card(&mut payload, &pystr(&body["conv_id"]));
    if truthy(&body["unregister"]) {
        unregister_member_hub(&pystr(&body["conv_id"]));
    }
    Value::Object(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_member_in_a_group_turn_gets_its_hubs_and_badge_until_it_ends() {
        register_member_hub(" m9 ", &[" g1 ".into(), "".into(), "g2".into()], &json!({"name": "Seat"}));
        let mut card = Map::new();
        member_card(&mut card, "m9");
        assert_eq!(Value::Object(card), json!({"group_ids": ["g1", "g2"], "author": {"name": "Seat"}}));
        unregister_member_hub("m9");
        let mut card = Map::new();
        member_card(&mut card, "m9");
        assert!(card.is_empty());
        register_member_hub("m8", &[], &json!({}));
        member_card(&mut card, "m8");
        assert!(card.is_empty(), "an empty chain and badge add nothing");
        unregister_member_hub("m8");
    }
}
