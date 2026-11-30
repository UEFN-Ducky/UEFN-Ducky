//! The Verse in-game test harness (`backend/testing/verse_harness.py`): the scaffold device,
//! `[DUCKY-TEST]` log parsing, test discovery, simulation scenarios under `.ducky/tests/`,
//! adding an `Expect*` case, and checking a simulation's effects.
//!
//! Files are read and written as Python does (straight to disk, `\n` line ends).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::files::paths::pyrepr;
use crate::store::pyjson::{pystr, truthy};

pub const TEST_TAG: &str = "[DUCKY-TEST]";
pub const HARNESS_REL: &str = "Verse/DuckyTests/ducky_test_device.verse";
pub const SCENARIOS_DIR: &str = ".ducky/tests";

static RESULT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[DUCKY-TEST\]\s+(PASS|FAIL|SKIP)\s+(\S+)\s*:\s*(.*)$").expect("result regex"));
static EXPECT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"Expect(?:Equal|True|InRange)\w*\s*\(\s*"([^"]+)""#).expect("expect regex"));
static UNSAFE_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w\-]+").expect("name regex"));

pub const SCAFFOLD_TEMPLATE: &str = r#"using { /Fortnite.com/Devices }
using { /Verse.org/Simulation }
using { /UnrealEngine.com/Temporary/Diagnostics }

# Ducky Tester harness — auto-generated scaffold.
# Add cases in RunAllTests(). Results print as: [DUCKY-TEST] PASS|FAIL name: detail

ducky_test_device := class(creative_device):

    var PassCount : int = 0
    var FailCount : int = 0

    ExpectEqual<public>(Name : string, Actual : int, Expected : int) : void =
        if (Actual = Expected):
            set PassCount += 1
            Print("[DUCKY-TEST] PASS {Name}: got {Actual}")
        else:
            set FailCount += 1
            Print("[DUCKY-TEST] FAIL {Name}: expected {Expected} got {Actual}")

    ExpectTrue<public>(Name : string, Condition : logic) : void =
        if (Condition?):
            set PassCount += 1
            Print("[DUCKY-TEST] PASS {Name}: true")
        else:
            set FailCount += 1
            Print("[DUCKY-TEST] FAIL {Name}: expected true")

    ExpectInRange<public>(Name : string, Actual : float, Lo : float, Hi : float) : void =
        if (Actual >= Lo and Actual <= Hi):
            set PassCount += 1
            Print("[DUCKY-TEST] PASS {Name}: {Actual} in [{Lo},{Hi}]")
        else:
            set FailCount += 1
            Print("[DUCKY-TEST] FAIL {Name}: {Actual} not in [{Lo},{Hi}]")

    RunAllTests<public>() : void =
        # Example leveling math — replace with your real formulas
        XpForLevel := 100
        ExpectEqual("leveling.xp_per_level", XpForLevel, 100)
        ExpectTrue("leveling.xp_positive", XpForLevel > 0)
        # Example movement value check
        WalkSpeed := 600.0
        ExpectInRange("movement.walk_speed", WalkSpeed, 100.0, 2000.0)

    OnBegin<override>()<suspends> : void =
        RunAllTests()
        Print("[DUCKY-TEST] PASS summary: {PassCount} passed, {FailCount} failed")
"#;

/// `parse_test_results`: the `[DUCKY-TEST]` lines of an editor log.
pub fn parse_test_results(lines: &[String]) -> Value {
    let mut results = Vec::new();
    for line in lines {
        let text = line.trim_end();
        match RESULT_RE.captures(text) {
            Some(m) => results.push(json!({"status": &m[1], "name": &m[2], "detail": m[3].trim(), "raw": text})),
            None if text.contains(TEST_TAG) && text.to_lowercase().contains("summary") => {
                let detail = text.split_once(TEST_TAG).map_or(text, |(_, after)| after).trim();
                results.push(json!({"status": "INFO", "name": "summary", "detail": detail, "raw": text}));
            }
            None => {}
        }
    }
    let count = |status: &str, skip_summary: bool| results.iter().filter(|r| r["status"] == status && !(skip_summary && r["name"] == "summary")).count();
    let (passed, failed, skipped) = (count("PASS", true), count("FAIL", false), count("SKIP", false));
    json!({"ok": failed == 0, "passed": passed, "failed": failed, "skipped": skipped, "results": results, "total": passed + failed + skipped})
}

/// `read_text`: lossy UTF-8 with universal newlines.
#[allow(clippy::disallowed_methods)]
fn read_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n"))
}

fn rel(path: &Path, root: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

fn stem(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `sorted(folder.glob("*<ext>"))` on Windows: names matched and ordered case-insensitively.
#[allow(clippy::disallowed_methods)]
fn glob(folder: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(folder)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().ends_with(ext))).collect())
        .unwrap_or_default();
    out.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    out
}

#[allow(clippy::disallowed_methods)]
fn is_dir(path: &Path) -> bool {
    path.is_dir()
}

#[allow(clippy::disallowed_methods)]
fn is_file(path: &Path) -> bool {
    path.is_file()
}

/// `list_harness_tests`: the `Expect*` cases of `Verse/DuckyTests/*.verse` and the
/// `.ducky/tests/*.json` scenarios.
pub fn list_harness_tests(project_root: &str) -> Vec<Value> {
    let root = Path::new(project_root);
    let mut tests = Vec::new();
    let ducky_tests = root.join("Verse").join("DuckyTests");
    if is_dir(&ducky_tests) {
        for path in glob(&ducky_tests, ".verse") {
            let Some(text) = read_text(&path) else { continue };
            let rel = rel(&path, root);
            let names: Vec<String> = EXPECT_RE.captures_iter(&text).map(|m| m[1].to_string()).collect();
            if names.is_empty() {
                tests.push(json!({"id": format!("verse:{rel}"), "name": stem(&path), "kind": "verse_harness", "path": rel, "cases": []}));
            }
            for name in names {
                tests.push(json!({"id": format!("verse:{rel}:{name}"), "name": name, "kind": "verse_harness", "path": rel, "cases": [name]}));
            }
        }
    }
    let scenarios = root.join(SCENARIOS_DIR);
    if is_dir(&scenarios) {
        for path in glob(&scenarios, ".json") {
            let Some(data) = read_text(&path).and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
            let pick = |key: &str| data.get(key).filter(|v| truthy(v)).cloned();
            tests.push(json!({
                "id": format!("sim:{}", stem(&path)),
                "name": pick("name").unwrap_or_else(|| json!(stem(&path))),
                "kind": "simulation",
                "path": rel(&path, root),
                "device": data.get("device").cloned().unwrap_or(Value::Null),
                "event": pick("event").unwrap_or_else(|| json!("InteractedWithEvent")),
                "cases": pick("expect_effects").unwrap_or_else(|| json!([])),
            }));
        }
    }
    tests
}

/// `save_simulation_scenario`: `.ducky/tests/<safe name>.json`.
#[allow(clippy::disallowed_methods)]
pub fn save_simulation_scenario(project_root: &str, name: &str, device: &str, event: &str, expect_effects: &[Value]) -> Result<Value, String> {
    let root = Path::new(project_root);
    let dest_dir = root.join(SCENARIOS_DIR);
    std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
    let safe = UNSAFE_NAME.replace_all(name.trim(), "_").into_owned();
    let path = dest_dir.join(format!("{}.json", if safe.is_empty() { "scenario" } else { &safe }));
    let payload = json!({"name": name, "device": device, "event": event, "expect_effects": expect_effects});
    let text = crate::plugins::store::manifest_text(payload.as_object().expect("an object"));
    crate::skills::frontmatter::write_text(&path, &text).map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "path": rel(&path, root), "scenario": payload}))
}

/// `load_simulation_scenario`: a scenario by stem, id (`sim:stem`) or relative path.
pub fn load_simulation_scenario(project_root: &str, name_or_path: &str) -> Result<Value, String> {
    let root = Path::new(project_root);
    let raw = name_or_path.trim();
    let raw = raw.strip_prefix("sim:").unwrap_or(raw);
    let dir = root.join(SCENARIOS_DIR);
    let as_path = Path::new(raw);
    let name = as_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut candidates = vec![dir.join(format!("{raw}.json")), root.join(raw), dir.join(name)];
    if !raw.ends_with(".json") {
        candidates.insert(0, dir.join(format!("{}.json", stem(as_path))));
    }
    for path in candidates {
        if is_file(&path) {
            let text = read_text(&path).unwrap_or_default();
            let data: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            return Ok(json!({"ok": true, "path": rel(&path, root), "scenario": data}));
        }
    }
    Ok(json!({"ok": false, "error": format!("scenario not found: {}", pyrepr(name_or_path))}))
}

/// `_format_expect_line`: one `Expect*` call (kind: equal | true | in_range).
fn format_expect_line(kind: &str, name: &str, args: &Map<String, Value>) -> Result<String, String> {
    let k = if kind.is_empty() { "equal" } else { kind }.trim().to_lowercase().replace('-', "_");
    let safe_name = name.replace('"', "'");
    let arg = |key: &str, default: &str| args.get(key).map(pystr).unwrap_or_else(|| default.to_string());
    match k.as_str() {
        "equal" | "eq" => Ok(format!("        ExpectEqual(\"{safe_name}\", {}, {})", arg("actual", "Actual"), arg("expected", "0"))),
        "true" | "logic" => Ok(format!("        ExpectTrue(\"{safe_name}\", {})", arg("condition", "true"))),
        "in_range" | "range" | "inrange" => Ok(format!("        ExpectInRange(\"{safe_name}\", {}, {}, {})", arg("actual", "Actual"), arg("lo", "0.0"), arg("hi", "1.0"))),
        _ => Err(format!("unknown expect kind: {} (use equal|true|in_range)", pyrepr(kind))),
    }
}

/// `add_verse_test_case`'s keyword arguments.
#[derive(Default)]
pub struct Case<'a> {
    pub actual: &'a str,
    pub expected: &'a str,
    pub condition: &'a str,
    pub lo: &'a str,
    pub hi: &'a str,
    pub setup_line: &'a str,
}

/// `add_verse_test_case`: an `Expect*` case at the end of `RunAllTests()` (the scaffold is
/// written first when the harness file is missing). Err is the ValueError Python raises.
#[allow(clippy::disallowed_methods)]
pub fn add_verse_test_case(project_root: &str, name: &str, kind: &str, case: &Case) -> Result<Value, String> {
    let path = Path::new(project_root).join(HARNESS_REL);
    let created = !is_file(&path);
    if created {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, SCAFFOLD_TEMPLATE).map_err(|e| e.to_string())?;
    }
    let mut text = read_text(&path).ok_or_else(|| format!("cannot read {HARNESS_REL}"))?;
    if text.contains(&format!("\"{name}\"")) || text.contains(&format!("'{name}'")) {
        return Ok(json!({"ok": true, "path": HARNESS_REL, "added": false, "note": format!("case {} already present", pyrepr(name)), "created_scaffold": created}));
    }
    let mut args = Map::new();
    for (key, value, present) in [("actual", case.actual, !case.actual.is_empty()), ("expected", case.expected, !case.expected.is_empty()), ("condition", case.condition, !case.condition.is_empty()), ("lo", case.lo, !case.lo.is_empty()), ("hi", case.hi, !case.hi.is_empty())] {
        if present {
            args.insert(key.into(), json!(value));
        }
    }
    let line = format_expect_line(kind, name, &args)?;
    let setup = if case.setup_line.trim().is_empty() { String::new() } else { format!("        {}\n", case.setup_line.trim_end()) };
    let block = format!("{setup}{line}\n");
    match text.find("    OnBegin<override>()") {
        None => text = format!("{}\n{block}", text.trim_end()),
        Some(at) => {
            let gap = if text[..at].contains("RunAllTests") { "\n" } else { "" };
            text = format!("{}{block}{gap}{}", &text[..at], &text[at..]);
        }
    }
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "path": HARNESS_REL, "added": true, "case": name, "kind": kind, "line": line.trim(), "created_scaffold": created}))
}

/// `compare_simulation_effects`: each expected effect kind is in the simulation's effects.
pub fn compare_simulation_effects(sim_result: &Value, expect_effects: &[Value]) -> Value {
    let effects = sim_result["effects"].as_array().map(Vec::as_slice).unwrap_or_default();
    let got: BTreeSet<String> = effects.iter().map(|e| if truthy(&e["kind"]) { pystr(&e["kind"]) } else { String::new() }).collect();
    let missing: Vec<&Value> = expect_effects.iter().filter(|e| truthy(e) && !e.as_str().is_some_and(|k| got.contains(k))).collect();
    let ok = missing.is_empty() && sim_result.get("ok").is_none_or(truthy);
    json!({"ok": ok, "expected": expect_effects, "got": got, "missing": missing, "effect_count": effects.len(), "steps": sim_result["steps"]})
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn log_lines_count_passes_fails_and_the_summary() {
        let lines = ["x [DUCKY-TEST] PASS a.b: got 1  ", "[DUCKY-TEST] FAIL c: expected 2 got 3", "[DUCKY-TEST] PASS summary: 1 passed, 1 failed", "[DUCKY-TEST] Summary line"].map(String::from);
        let out = super::parse_test_results(&lines);
        assert_eq!((&out["passed"], &out["failed"], &out["total"]), (&json!(1), &json!(1), &json!(2)));
        assert_eq!(out["results"][3]["detail"], "Summary line");
    }

    #[test]
    fn missing_effects_are_named() {
        let sim = json!({"effects": [{"kind": "grant_item"}], "steps": 2});
        let out = super::compare_simulation_effects(&sim, &[json!("grant_item"), json!("hud"), json!("")]);
        assert_eq!((&out["ok"], &out["missing"]), (&json!(false), &json!(["hud"])));
    }
}
