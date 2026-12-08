//! The runaway guard: every automatic turn on a plan (a solo continue, a member's wake, a
//! lead's wake) is counted; once `auto_continue_budget` of them pass with no step finished,
//! the plan is paused and the person hears why. A finished step or a person's message to
//! the plan's chat starts the count again.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

use crate::agent::plans::tree::progress;
use crate::api::Api;
use crate::store::pyjson::int;

pub const BUDGET_DEFAULT: i64 = 12;

#[derive(Default)]
pub struct Budget {
    /// Plan chat id → (automatic turns since the last finished step, steps finished then).
    plans: HashMap<String, (i64, i64)>,
}

impl Budget {
    /// One automatic turn on `plan` with `done` steps finished. False = over `budget`:
    /// park the plan (its count starts again after).
    pub fn spend(&mut self, plan: &str, done: i64, budget: i64) -> bool {
        let entry = self.plans.entry(plan.to_string()).or_insert((0, done));
        if entry.1 != done {
            *entry = (0, done);
        }
        entry.0 += 1;
        if budget > 0 && entry.0 > budget {
            self.plans.remove(plan);
            return false;
        }
        true
    }

    pub fn reset(&mut self, plan: &str) {
        self.plans.remove(plan);
    }
}

pub static BUDGET: LazyLock<Mutex<Budget>> = LazyLock::new(Default::default);

/// The person wrote to `chat`: its plan's count starts again.
pub fn reset(chat: &str) {
    BUDGET.lock().unwrap_or_else(|e| e.into_inner()).reset(chat);
}

/// `auto_continue_budget` (0 = no limit).
pub async fn budget(api: &Api) -> i64 {
    crate::api::settings::load(api).await.ok().map(|st| st.get("auto_continue_budget").clone()).filter(|v| !v.is_null()).map_or(BUDGET_DEFAULT, |v| int(&v).max(0))
}

/// Spend one automatic turn on `plan`; false when it ran out: the plan is paused and the
/// person told. Call before starting the turn and skip the start on false.
pub async fn allow(api: &Api, plan: &Value, budget: i64) -> bool {
    let chat = crate::agent::plans::tree::s(&plan["chat_id"]);
    let done = int(&progress(plan)["completed"]);
    if BUDGET.lock().unwrap_or_else(|e| e.into_inner()).spend(&chat, done, budget) {
        return true;
    }
    let edit = crate::agent::plans::rules::PlanEdit { status: Some("paused".into()), reason: "runaway guard".into(), ..Default::default() };
    let root = crate::api::settings::load(api).await.map(|st| crate::store::pyjson::pystr(st.get("uefn_project_root")).trim().to_string()).unwrap_or_default();
    // Boxed: the save runs the keeper again, which can land back here.
    let _ = Box::pin(crate::agent::plans::store::update_plan(api, &chat, edit, &root)).await;
    let status = format!("Paused the plan: {budget} automatic turns finished no step. Look at it, then press Play to go on.");
    crate::notify::alert(api, crate::notify::Alert { title: crate::agent::plans::tree::s(&plan["title"]), status, level: "ask".into(), kind: "chat".into(), target_id: chat, detail: String::new() });
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_parks_after_its_budget_and_a_finished_step_resets_it() {
        let mut b = Budget::default();
        assert!((0..3).all(|_| b.spend("p", 0, 3)));
        assert!(!b.spend("p", 0, 3), "the 4th turn with nothing finished parks it");
        assert!(b.spend("p", 0, 3), "after parking the count starts again");
        assert!(b.spend("p", 0, 3) && b.spend("p", 0, 3));
        assert!(b.spend("p", 1, 3), "a finished step resets the count");
        assert!(b.spend("p", 1, 3) && b.spend("p", 1, 3));
        assert!(!b.spend("p", 1, 3));
        assert!((0..50).all(|_| b.spend("q", 0, 0)), "0 = no limit");
        b.spend("r", 0, 1);
        b.reset("r");
        assert!(b.spend("r", 0, 1), "a person's message resets it");
    }
}
