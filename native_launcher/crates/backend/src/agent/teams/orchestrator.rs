//! Who is on which team (`a2a_broker.py::_groups_by_member` and the team predicates
//! on top of it): read from the group chats' rosters.
//!
//! ponytail: team creation (`ducky_swarm.py`, `swarm_build.py`, `swarm_preview.py`) stays
//! on the Python tool server; it seats agents through the chats API, which is ported
//! piece by piece.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::store::pyjson::{pystr, truthy};

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub id: String,
    pub leader: String,
}

/// Chat id → the groups that list it as a member.
#[derive(Clone, Debug, Default)]
pub struct Teams {
    containing: HashMap<String, Vec<Group>>,
}

impl Teams {
    /// From every chat (rows as stored); a chat that is not a group adds nothing.
    pub fn from_chats(chats: &[Value]) -> Teams {
        let mut containing: HashMap<String, Vec<Group>> = HashMap::new();
        for chat in chats.iter().filter(|chat| chat.get("is_group").is_some_and(truthy)) {
            let group = Group { id: pystr(&chat["id"]), leader: chat.get("leader_conv_id").filter(|v| truthy(v)).map(pystr).unwrap_or_default() };
            for row in chat["group_members"].as_array().into_iter().flatten().filter(|row| row.is_object()) {
                let id = row.get("member_conv_id").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
                if !id.is_empty() {
                    containing.entry(id).or_default().push(group.clone());
                }
            }
        }
        Teams { containing }
    }

    /// `_enclosing_groups`: every group holding the chat, directly or through nested groups.
    pub fn enclosing(&self, conv_id: &str) -> Vec<&Group> {
        let (mut seen, mut found, mut frontier) = (HashSet::new(), Vec::new(), vec![conv_id.to_string()]);
        while let Some(next) = frontier.pop() {
            for group in self.containing.get(&next).into_iter().flatten() {
                if seen.insert(group.id.clone()) {
                    found.push(group);
                    frontier.push(group.id.clone());
                }
            }
        }
        found
    }

    fn ids(&self, conv_id: &str) -> HashSet<&str> {
        self.enclosing(conv_id).into_iter().map(|g| g.id.as_str()).collect()
    }

    fn leads(&self, sender: &str, receiver: &str) -> bool {
        self.enclosing(receiver).iter().any(|g| g.leader == sender)
    }

    /// `team_role`: top_lead, sub_lead, member or solo.
    pub fn team_role(&self, conv_id: &str) -> &'static str {
        let led: HashSet<&str> = self.containing.values().flatten().filter(|g| g.leader == conv_id).map(|g| g.id.as_str()).collect();
        if !led.is_empty() {
            return if led.iter().any(|id| self.containing.contains_key(*id)) { "sub_lead" } else { "top_lead" };
        }
        if self.enclosing(conv_id).is_empty() { "solo" } else { "member" }
    }

    /// `_teammates`: both chats sit in one team.
    pub fn teammates(&self, sender: &str, receiver: &str) -> bool {
        let mine = self.ids(sender);
        !mine.is_empty() && !mine.is_disjoint(&self.ids(receiver))
    }

    /// `leads_receiver`: the sender leads a group holding the receiver (authority flows down).
    pub fn leads_receiver(&self, sender: &str, receiver: &str) -> bool {
        !sender.is_empty() && !receiver.is_empty() && sender != receiver && !self.containing.is_empty() && self.leads(sender, receiver)
    }

    /// `_answer_needs_action`: an answer to a leader is repeated until it acts; within a
    /// team or down from a leader it is delivered once.
    pub fn answer_needs_action(&self, sender: &str, receiver: &str) -> bool {
        if self.containing.is_empty() || self.leads(receiver, sender) {
            return true;
        }
        if self.leads(sender, receiver) {
            return false;
        }
        self.ids(sender).is_disjoint(&self.ids(receiver))
    }
}

/// The teams as the account's chats say now.
pub async fn load(api: &crate::api::Api) -> Teams {
    Teams::from_chats(&crate::agent::plans::team::all_chats(api).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn teams() -> Teams {
        Teams::from_chats(&[
            json!({"id": "top", "is_group": true, "leader_conv_id": "boss", "group_members": [{"member_conv_id": "boss"}, {"member_conv_id": "sub"}, "junk"]}),
            json!({"id": "sub", "is_group": true, "leader_conv_id": "lead", "group_members": [{"member_conv_id": " lead "}, {"member_conv_id": "a"}, {"member_conv_id": "b"}]}),
            json!({"id": "a", "group_members": [{"member_conv_id": "x"}]}),
        ])
    }

    #[test]
    fn roles_and_authority_follow_nested_rosters() {
        let t = teams();
        assert_eq!([t.team_role("boss"), t.team_role("lead"), t.team_role("a"), t.team_role("x")], ["top_lead", "sub_lead", "member", "solo"]);
        assert!(t.leads_receiver("boss", "a") && t.leads_receiver("lead", "a"));
        assert!(!t.leads_receiver("a", "lead") && !t.leads_receiver("a", "a"));
        assert!(t.teammates("a", "b") && t.teammates("a", "boss") && !t.teammates("a", "x"));
        // To a leader: repeated; down or sideways: once; strangers: repeated.
        assert!(t.answer_needs_action("a", "lead"));
        assert!(!t.answer_needs_action("lead", "a") && !t.answer_needs_action("a", "b"));
        assert!(t.answer_needs_action("a", "x"));
        assert!(Teams::default().answer_needs_action("a", "b") && !Teams::default().leads_receiver("a", "b"));
    }
}
