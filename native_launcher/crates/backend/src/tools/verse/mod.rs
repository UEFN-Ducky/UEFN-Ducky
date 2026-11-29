//! The Verse helpers of `backend/tools/verse/` that had no Rust port: the compiler's fix
//! hints, the plugin template build check, and the wiring preflight.

pub mod compile_hints;
pub mod template_verify;
pub mod wire_preflight;

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::store::pyjson::pystr;
use crate::tools::Run;

/// The parity probe (`POST /__rs/tools/verse/probe`): `{fn, ...}` runs one helper on made-up
/// data, as Python's function of the same name does.
pub fn probe(body: &Value) -> Value {
    let message = pystr(&body["message"]);
    let written = body["written"].as_object().cloned().unwrap_or_default();
    match body["fn"].as_str().unwrap_or_default() {
        "hints_for" => json!(compile_hints::hints_for(&message)),
        "parse_compile_message" => {
            let (per_file, other) = template_verify::parse_compile_message(&message, &written);
            json!([per_file, other])
        }
        "files_for" => json!(template_verify::files_for(&body["row"].as_object().cloned().unwrap_or_default())),
        "report" => {
            let mut out = Map::new();
            template_verify::report(&mut out, &body["compiled"], &written);
            Value::Object(out)
        }
        other => json!({"error": format!("no probe {other}")}),
    }
}

/// The `uefn` plugin's tools here (`@plugin_mcp_tool("uefn")`), in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([("verse_template_verify", (|args, who| Box::pin(template_verify::verse_template_verify(args, who))) as Run)])
}
