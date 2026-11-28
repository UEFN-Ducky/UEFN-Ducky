//! UEFN Verse compiler error codes to one-line fix hints for the agent
//! (`backend/tools/verse/compile_hints.py`).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

pub const COMPILE_HINTS: [(&str, &str); 13] = [
    ("3512", "A helper with no effect specifier is no_rollback and cannot run inside if/[]/<decides>; add <transacts> (or <computes>) to the helper, or bind its result to a local before the if. Also raised for int `/` outside a failure context (use Floor[]) and for constructing a <transacts> class at module scope."),
    ("3582", "Field initialisers must be literals/archetypes; a function call there is divergent. Set the value in OnBegin."),
    ("3593", "Only top-level Assets-digest modules are importable and scoped classes cannot be constructed elsewhere; move the asset up a folder or expose a <public> module."),
    ("3588", "Ambiguous identifier: a local/field shadows a module function (commonly Distance with SpatialMath imported). Rename it."),
    ("3532", "Ambiguous identifier: a local/field shadows a module function (commonly Distance with SpatialMath imported) or a Content/Verse folder module. Rename it."),
    ("3104", "Dangling `=`: keep the function signature and `=` on one line; check for an empty body."),
    ("3506", "Unknown identifier/member: search_verse_digest before using it; check the using path (e.g. /Verse.org/SceneGraph for collision_point/FindSweepHits)."),
    ("3509", "Type mismatch: int `/` yields rational (use Floor[x / 60.0] on a float); ToString has no logic overload; array literals are array{} not array:."),
    ("3524", "`for` needs an array, map or generator after ':'; check the import for the generator's type."),
    ("3511", "<decides> functions are called with [] not ()."),
    ("3514", "`_` is reserved; name the binding."),
    ("3100", "Parse error: check 4-space indentation, `#` comments, and unbalanced braces. A lone `{}` on its own line under `if (...):`/`else:` is this error — put it on the head line: `if (set M[K] = V) {}`."),
    ("9002", "Asset module not found in the Assets digest; the asset must exist in the project Content folder and be built once."),
];

const UNKNOWN_HINT: &str = "No canned hint for this code; read the message, then skill_read_subskill('verse','compile_errors') and search_verse_digest for any named identifier.";

static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Script error (\d+)").expect("code pattern"));

/// `extract_codes`: how often each `Script error NNNN` code appears.
pub fn extract_codes(message: &str) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for found in CODE.captures_iter(message) {
        *counts.entry(found[1].to_string()).or_insert(0) += 1;
    }
    counts
}

fn hint(code: &str) -> &'static str {
    COMPILE_HINTS.iter().find(|(c, _)| *c == code).map_or(UNKNOWN_HINT, |(_, h)| h)
}

/// `hints_for`: `[{code, count, hint, subskill: "compile_errors"}]`, most frequent first,
/// then by code.
pub fn hints_for(message: &str) -> Vec<Value> {
    let mut counts: Vec<(String, usize)> = extract_codes(message).into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    counts.into_iter().map(|(code, count)| json!({"code": code, "count": count, "hint": hint(&code), "subskill": "compile_errors"})).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn codes_are_counted_and_hinted_most_frequent_first() {
        let message = "a.verse(1,1, 1,2) : Script error 3506: x\nScript error 3512: y\nScript error 3506: z\nScript error 1234: w";
        let out = super::hints_for(message);
        assert_eq!(out.iter().map(|h| h["code"].as_str().unwrap()).collect::<Vec<_>>(), ["3506", "1234", "3512"]);
        assert_eq!(out[0]["count"], 2);
        assert!(out[0]["hint"].as_str().unwrap().starts_with("Unknown identifier/member"));
        assert!(out[1]["hint"].as_str().unwrap().starts_with("No canned hint"));
        assert_eq!(out[2]["subskill"], json!("compile_errors"));
        assert!(super::hints_for("").is_empty());
    }
}
