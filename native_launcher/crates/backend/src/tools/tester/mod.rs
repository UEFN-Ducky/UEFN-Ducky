//! The tester's helpers and tools (`backend/testing/`, `backend/tools/tester/`): the offline
//! device-graph simulator, the Verse test harness, the live graph and play session, and
//! the suite's MCP tools.

pub mod device_sim;
pub mod harness;
pub mod live;
pub mod session;
pub mod suite;

use serde_json::{json, Value};

use crate::store::pyjson::{int, pystr};

/// The parity probe (`POST /__rs/tools/tester/probe`): `{fn, ...}` runs one helper on
/// made-up data, as Python's function of the same name does.
pub fn probe(body: &Value) -> Value {
    let arg = |key: &str| pystr(&body[key]);
    let root = arg("root");
    let list = |key: &str| body[key].as_array().cloned().unwrap_or_default();
    let done = |out: Result<Value, String>| out.unwrap_or_else(|raised| json!({"raised": raised}));
    match body["fn"].as_str().unwrap_or_default() {
        "resolve_semantics" => {
            let (key, entry) = device_sim::resolve_semantics(&pystr(&body["cls"]), &pystr(&body["kind"]));
            json!([key, entry])
        }
        "simulate_device_event" => {
            let depth = body.get("max_depth").map_or(12, int);
            device_sim::simulate_device_event(&body["snapshot"], &pystr(&body["device"]), body["event"].as_str().unwrap_or_default(), depth)
        }
        "device_graph_audit" => device_sim::device_graph_audit(&body["snapshot"]),
        "scan_verse_devices_from_files" => device_sim::scan_verse_devices_from_files(&pystr(&body["root"])),
        "scaffold_content" => json!(harness::SCAFFOLD_TEMPLATE),
        "parse_test_results" => harness::parse_test_results(&list("lines").iter().map(pystr).collect::<Vec<_>>()),
        "list_harness_tests" => json!(harness::list_harness_tests(&root)),
        "save_simulation_scenario" => done(harness::save_simulation_scenario(&root, &arg("name"), &arg("device"), &arg("event"), &list("expect_effects"))),
        "load_simulation_scenario" => done(harness::load_simulation_scenario(&root, &arg("name_or_path"))),
        "add_verse_test_case" => {
            let text = |key: &str| body[key].as_str().unwrap_or_default();
            let case = harness::Case { actual: text("actual"), expected: text("expected"), condition: text("condition"), lo: text("lo"), hi: text("hi"), setup_line: text("setup_line") };
            done(harness::add_verse_test_case(&root, &arg("name"), body["kind"].as_str().unwrap_or("equal"), &case))
        }
        "compare_simulation_effects" => harness::compare_simulation_effects(&body["sim_result"], &list("expect_effects")),
        "coerce_snapshot" => live::coerce_snapshot(&body["raw"], &arg("source")).unwrap_or(Value::Null),
        "from_epic_status" => session::from_epic_status(&session::as_dict(&body["raw"])),
        other => json!({"error": format!("no probe {other}")}),
    }
}
