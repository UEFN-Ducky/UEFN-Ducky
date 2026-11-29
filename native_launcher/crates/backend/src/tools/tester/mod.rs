//! The tester's helpers and tools (`backend/testing/`, `backend/tools/tester/`): the offline
//! device-graph simulator.

pub mod device_sim;

use serde_json::{json, Value};

use crate::store::pyjson::{int, pystr};

/// The parity probe (`POST /__rs/tools/tester/probe`): `{fn, ...}` runs one helper on
/// made-up data, as Python's function of the same name does.
pub fn probe(body: &Value) -> Value {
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
        other => json!({"error": format!("no probe {other}")}),
    }
}
