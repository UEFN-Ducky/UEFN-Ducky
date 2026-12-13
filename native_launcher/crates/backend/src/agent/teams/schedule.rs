//! The schedule review of a plan about to be seated as a swarm (`ducky_swarm_create` with
//! `from_plan`): what must be fixed before a build, and how much waiting is left in it.
//!
//! Dec 13 2026: a lead did this by hand on a 227-step plan before seating it. It kept every
//! task, gave each file one owner, split the work so more seats start at once (8 to 19), cut
//! the longest chain of `after` (24 steps to 8) and put every test in one last phase behind
//! every build step. The person asked for every swarm to get that same review, so the preview
//! of a plan's swarm now carries it: the findings, and the two numbers that say how much the
//! team will wait.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use super::swarm::{seats_from_plan, walk_seats};
use crate::store::pyjson::{pystr, truthy};

/// Names listed in one finding, at most.
const MAX_SHOWN: usize = 8;
/// A chain's steps named in the reply, at most (its first and last ones).
const MAX_CHAIN_SHOWN: usize = 12;
/// Seats of these Duckies run tests: each waits for every build seat.
const TESTERS: [&str; 4] = ["tester", "playtester", "qa-review", "qa"];
/// Seats that judge the tests' results: neither built nor a test run.
const REVIEWERS: [&str; 1] = ["reviewer"];

/// `str(x or "")`.
fn s(v: &Value) -> String {
    if truthy(v) { pystr(v) } else { String::new() }
}

fn walk<'a>(nodes: &'a Value, out: &mut Vec<&'a Value>) {
    for n in nodes.as_array().into_iter().flatten().filter(|n| n.is_object()) {
        out.push(n);
        walk(&n["children"], out);
    }
}

fn shown(items: &[String]) -> String {
    let head = items.iter().take(MAX_SHOWN).cloned().collect::<Vec<_>>().join(", ");
    if items.len() > MAX_SHOWN { format!("{head} and {} more", items.len() - MAX_SHOWN) } else { head }
}

/// Every step `start` waits for, directly or through others.
fn before<'a>(start: &'a str, waits: &'a HashMap<String, Vec<String>>) -> HashSet<&'a str> {
    let (mut seen, mut todo) = (HashSet::new(), vec![start]);
    while let Some(id) = todo.pop() {
        for d in waits.get(id).into_iter().flatten() {
            if seen.insert(d.as_str()) {
                todo.push(d.as_str());
            }
        }
    }
    seen
}

/// The review of `plan`, whose seats (`plan_seats`) and step prerequisites (`step_deps`) the
/// caller already has: `{seats, starts, longest_chain: {steps, path}, problems, warnings,
/// summary}`. `problems` stop a build; `warnings` and the numbers say where the team waits.
/// Finished steps count as done: only open work is scheduled, as the keeper hands it out (a
/// seat does one step at a time, the first in plan order that can start).
pub(super) fn review(plan: &Value, seats: &[Value], deps: &HashMap<String, Vec<String>>) -> Value {
    let mut nodes = Vec::new();
    walk(&plan["nodes"], &mut nodes);
    let title: HashMap<String, String> = nodes.iter().map(|n| (s(&n["id"]), s(&n["content"]).trim().to_string())).collect();
    let name = |id: &str| title.get(id).filter(|t| !t.is_empty()).cloned().unwrap_or_else(|| id.to_string());
    let done: HashSet<String> = nodes.iter().filter(|n| ["completed", "cancelled"].contains(&s(&n["status"]).as_str())).map(|n| s(&n["id"])).collect();
    let (mut problems, mut warnings) = (Vec::<String>::new(), Vec::<String>::new());

    // An id two steps share: an `after` can't tell them apart.
    let mut uses: HashMap<String, usize> = HashMap::new();
    for n in &nodes {
        *uses.entry(s(&n["id"])).or_default() += 1;
    }
    let mut twice: Vec<String> = uses.iter().filter(|(_, n)| **n > 1).map(|(id, _)| format!("`{id}`")).collect();
    twice.sort();
    if !twice.is_empty() {
        problems.push(format!("Ids used by more than one step ({}): give each step its own id.", shown(&twice)));
    }
    let mut missing = Vec::new();
    for n in &nodes {
        for r in n["after"].as_array().into_iter().flatten().map(pystr).filter(|r| !title.contains_key(r)) {
            missing.push(format!("{} waits for `{r}`", name(&s(&n["id"]))));
        }
    }
    if !missing.is_empty() {
        problems.push(format!("Waits for steps that don't exist ({}): use ids from the plan's outline.", shown(&missing)));
    }

    // The open work as the keeper hands it out (`turn::keeper::open_leaves`): a seat does one
    // step at a time, the first in plan order whose `after` is finished. A later step that can
    // start never waits behind an earlier one that can't, so only `after` can stop a plan.
    let open: Vec<(String, Vec<String>)> = seats
        .iter()
        .map(|seat| (s(&seat["id"]), seat["steps"].as_array().into_iter().flatten().map(|st| s(&st["id"])).filter(|id| !done.contains(id)).collect::<Vec<_>>()))
        .filter(|(_, steps)| !steps.is_empty())
        .collect();
    let known: HashSet<&str> = open.iter().flat_map(|(_, steps)| steps.iter().map(String::as_str)).collect();
    let waits: HashMap<String, Vec<String>> = open
        .iter()
        .flat_map(|(_, steps)| steps)
        .map(|id| {
            let mut w: Vec<String> = deps.get(id).into_iter().flatten().filter(|d| *d != id && known.contains(d.as_str())).cloned().collect();
            w.sort();
            w.dedup();
            (id.clone(), w)
        })
        .collect();

    // Rounds of one step per seat. `round`: the round a step runs in. `held_by`: the step of the
    // round before that it came after, an `after` of its own or its seat's last step.
    let mut left: Vec<Vec<&str>> = open.iter().map(|(_, steps)| steps.iter().map(String::as_str).collect()).collect();
    let mut last: Vec<Option<&str>> = vec![None; left.len()];
    let mut round: HashMap<&str, usize> = HashMap::new();
    let mut held_by: HashMap<&str, &str> = HashMap::new();
    let (mut rounds, mut starts) = (0, 0);
    loop {
        let picks: Vec<(usize, usize)> = left
            .iter()
            .enumerate()
            .filter_map(|(seat, steps)| steps.iter().position(|id| waits[*id].iter().all(|d| round.contains_key(d.as_str()))).map(|at| (seat, at)))
            .collect();
        if picks.is_empty() {
            break;
        }
        rounds += 1;
        if rounds == 1 {
            starts = picks.len();
        }
        for (seat, at) in picks {
            let id = left[seat].remove(at);
            if let Some(prev) = waits[id].iter().map(String::as_str).chain(last[seat]).filter(|p| round.get(p) == Some(&(rounds - 1))).max() {
                held_by.insert(id, prev);
            }
            round.insert(id, rounds);
            last[seat] = Some(id);
        }
    }
    // Steps no round could start: each waits for another one left, so follow them until one repeats.
    let mut stuck: Vec<&str> = left.iter().flatten().copied().collect();
    stuck.sort();
    if let Some(first) = stuck.first() {
        let inside: HashSet<&str> = stuck.iter().copied().collect();
        let (mut at, mut path) = (*first, vec![*first]);
        while let Some(next) = waits[at].iter().map(String::as_str).filter(|d| inside.contains(d)).min() {
            if let Some(i) = path.iter().position(|p| *p == next) {
                path = path[i..].to_vec();
                path.push(next);
                break;
            }
            path.push(next);
            at = next;
        }
        let ring: Vec<String> = path.iter().rev().map(|id| name(id)).collect();
        problems.push(format!("Steps wait for each other ({}): take one of them out of an `after`.", ring.join(" → ")));
    }
    // The longest chain is as long as the rounds: every step came after one of the round before.
    let mut chain: Vec<String> = Vec::new();
    if stuck.is_empty() {
        let mut at = round.iter().filter(|(_, r)| **r == rounds).map(|(id, _)| *id).min();
        // One step per round at most, so ids used twice (a problem above) can't make this spin.
        for _ in 0..rounds {
            let Some(id) = at else { break };
            chain.push(name(id));
            at = held_by.get(id).copied();
        }
        chain.reverse();
    }

    // Tests run once, on everything: a test seat waits for every build seat's last step.
    let roles: HashMap<String, String> = walk_seats(&seats_from_plan(plan)).iter().map(|x| (s(&x["sub_plan"]["id"]), s(&x["profile"]).trim().to_lowercase())).collect();
    let role = |seat: &str| roles.get(seat).map(String::as_str).unwrap_or_default();
    let builds: Vec<&(String, Vec<String>)> = open.iter().filter(|(seat, _)| !TESTERS.contains(&role(seat)) && !REVIEWERS.contains(&role(seat))).collect();
    let mut early = Vec::new();
    for (seat, steps) in open.iter().filter(|(seat, _)| TESTERS.contains(&role(seat))) {
        let waited = before(&steps[0], &waits);
        let unbuilt: Vec<String> = builds.iter().filter(|(_, own)| own.last().is_some_and(|last| !waited.contains(last.as_str()))).map(|(id, _)| name(id)).collect();
        if !unbuilt.is_empty() {
            early.push(format!("{} before {}", name(seat), shown(&unbuilt)));
        }
    }
    if !early.is_empty() {
        warnings.push(format!(
            "Tests can start before the build is in ({}): put every test run in one last phase whose `after` names every build section, so it runs once on one revision.",
            shown(&early)
        ));
    }
    let thin: Vec<String> = seats
        .iter()
        .flat_map(|seat| seat["steps"].as_array().cloned().unwrap_or_default())
        .filter(|st| !done.contains(&s(&st["id"])) && !s(&st["body"]).to_lowercase().replace('-', " ").contains("done when"))
        .map(|st| name(&s(&st["id"])))
        .collect();
    if !thin.is_empty() {
        warnings.push(format!("{} step{} with no Done when (cut or thin instructions): {}.", thin.len(), if thin.len() == 1 { "" } else { "s" }, shown(&thin)));
    }

    let mut summary = vec![format!("{starts} of {} seat{} start at once", open.len(), if open.len() == 1 { "" } else { "s" })];
    if !chain.is_empty() {
        summary.push(format!("longest chain {} step{}", chain.len(), if chain.len() == 1 { "" } else { "s" }));
    }
    if !problems.is_empty() {
        summary.push(format!("{} to fix before a build", problems.len()));
    }
    let summary = summary.join(" · ");
    let steps = chain.len();
    if chain.len() > MAX_CHAIN_SHOWN {
        let tail = chain.split_off(chain.len() - MAX_CHAIN_SHOWN / 2);
        chain.truncate(MAX_CHAIN_SHOWN / 2);
        chain.push("…".into());
        chain.extend(tail);
    }
    json!({"seats": open.len(), "starts": starts, "longest_chain": {"steps": steps, "path": chain}, "problems": problems, "warnings": warnings, "summary": summary})
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "**Files:** `x`. **Done when:** it works.";

    fn step(id: &str, after: &[&str]) -> Value {
        json!({"id": id, "content": format!("Step {id}"), "status": "pending", "body_markdown": BODY, "after": after, "children": []})
    }

    fn section(id: &str, ducky: &str, after: &[&str], steps: Vec<Value>) -> Value {
        json!({"id": id, "content": format!("Sec {id}"), "status": "pending", "planned_assignee": ducky, "after": after, "body_markdown": format!("**Files:** `src/{id}/**`"), "children": steps})
    }

    /// The seats and prerequisites as `plan_seats` and `step_deps` give them, for a flat plan.
    fn graph(plan: &Value) -> (Vec<Value>, HashMap<String, Vec<String>>) {
        let sections: Vec<&Value> = plan["nodes"].as_array().unwrap().iter().collect();
        let leaves = |id: &str| sections.iter().find(|sec| sec["id"] == id).map(|sec| sec["children"].as_array().unwrap().iter().map(|st| s(&st["id"])).collect::<Vec<_>>());
        let refs = |ids: &Value| ids.as_array().into_iter().flatten().map(pystr).flat_map(|r| leaves(&r).unwrap_or_else(|| vec![r])).collect::<Vec<_>>();
        let mut deps = HashMap::new();
        let mut seats = Vec::new();
        for sec in &sections {
            let steps: Vec<Value> = sec["children"].as_array().unwrap().iter().map(|st| json!({"id": st["id"], "content": st["content"], "body": st["body_markdown"], "after": st["after"]})).collect();
            for st in sec["children"].as_array().unwrap() {
                deps.insert(s(&st["id"]), [refs(&sec["after"]), refs(&st["after"])].concat());
            }
            seats.push(json!({"name": sec["content"], "id": sec["id"], "steps": steps}));
        }
        (seats, deps)
    }

    fn reviewed(plan: &Value) -> Value {
        let (seats, deps) = graph(plan);
        review(plan, &seats, &deps)
    }

    #[test]
    fn the_numbers_say_who_starts_at_once_and_how_long_the_longest_chain_is() {
        // api and ui start together; ui's second step waits for api's interface; tests wait for both.
        let plan = json!({"nodes": [
            section("api", "developer", &[], vec![step("a1", &[]), step("a2", &[])]),
            section("ui", "developer", &[], vec![step("u1", &[]), step("u2", &["a1"])]),
            section("test", "tester", &["api", "ui"], vec![step("t1", &[])]),
        ]});
        let out = reviewed(&plan);
        assert_eq!((&out["seats"], &out["starts"], &out["longest_chain"]["steps"]), (&json!(3), &json!(2), &json!(3)));
        assert_eq!(out["longest_chain"]["path"], json!(["Step u1", "Step u2", "Step t1"]));
        assert_eq!((&out["problems"], &out["warnings"]), (&json!([]), &json!([])));
        assert_eq!(out["summary"], "2 of 3 seats start at once · longest chain 3 steps");
        // Finished work is not scheduled: with api done, nothing waits for it.
        let mut started = plan.clone();
        for st in started["nodes"][0]["children"].as_array_mut().unwrap() {
            st["status"] = json!("completed");
        }
        let out = reviewed(&started);
        assert_eq!((&out["seats"], &out["starts"], &out["longest_chain"]["steps"]), (&json!(2), &json!(1), &json!(3)));
    }

    #[test]
    fn what_blocks_a_build_is_named() {
        let plan = json!({"nodes": [
            section("api", "developer", &[], vec![step("a1", &["u1", "gone"])]),
            section("ui", "developer", &[], vec![step("u1", &["a1"])]),
            section("docs", "developer", &[], vec![step("d1", &[]), step("d1", &[])]),
        ]});
        let out = reviewed(&plan);
        let problems: Vec<String> = out["problems"].as_array().unwrap().iter().map(pystr).collect();
        assert_eq!(problems, [
            "Ids used by more than one step (`d1`): give each step its own id.",
            "Waits for steps that don't exist (Step a1 waits for `gone`): use ids from the plan's outline.",
            "Steps wait for each other (Step a1 → Step u1 → Step a1): take one of them out of an `after`.",
        ]);
        assert_eq!(out["longest_chain"], json!({"steps": 0, "path": []}));
        assert!(pystr(&out["summary"]).ends_with("3 to fix before a build"), "{out}");
    }

    #[test]
    fn tests_that_start_before_the_build_and_cut_instructions_are_warned_about() {
        let mut cut = step("u1", &[]);
        cut["body_markdown"] = json!("**Files:** `x`. **Do:** 1. Start the");
        let plan = json!({"nodes": [
            section("api", "developer", &[], vec![step("a1", &[])]),
            section("ui", "developer", &[], vec![cut]),
            section("test", "tester", &["api"], vec![step("t1", &[])]),
            section("judge", "reviewer", &["test"], vec![step("j1", &[])]),
        ]});
        let out = reviewed(&plan);
        assert_eq!(out["problems"], json!([]));
        assert_eq!(out["warnings"], json!([
            "Tests can start before the build is in (Sec test before Sec ui): put every test run in one last phase whose `after` names every build section, so it runs once on one revision.",
            "1 step with no Done when (cut or thin instructions): Step u1.",
        ]));
        assert_eq!(out["starts"], 2);
    }

    #[test]
    fn a_step_held_before_a_free_one_is_no_loop() {
        // The keeper hands a seat every step that can start: api does a2 while a1 waits for ui.
        // Read as "a seat's steps in order", this plan was refused as steps waiting for each other.
        let plan = json!({"nodes": [
            section("api", "developer", &[], vec![step("a1", &["u1"]), step("a2", &[])]),
            section("ui", "developer", &[], vec![step("u1", &["a2"])]),
        ]});
        let out = reviewed(&plan);
        assert_eq!(out["problems"], json!([]));
        assert_eq!((&out["starts"], &out["longest_chain"]["path"]), (&json!(1), &json!(["Step a2", "Step u1", "Step a1"])));
        assert_eq!(out["summary"], "1 of 2 seats start at once · longest chain 3 steps");
    }

    #[test]
    fn a_long_chain_shows_its_ends() {
        let steps: Vec<Value> = (0..20).map(|i| step(&format!("s{i:02}"), &[])).collect();
        let out = reviewed(&json!({"nodes": [section("one", "developer", &[], steps)]}));
        let path = out["longest_chain"]["path"].as_array().unwrap();
        assert_eq!((out["longest_chain"]["steps"].as_i64(), path.len()), (Some(20), MAX_CHAIN_SHOWN + 1));
        assert_eq!((&path[0], &path[6], &path[12]), (&json!("Step s00"), &json!("…"), &json!("Step s19")));
    }
}
