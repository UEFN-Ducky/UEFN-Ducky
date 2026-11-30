//! `uefn/level_viewport.py`'s tools not in `tools_uefn/simple.rs`.

use std::collections::HashMap;

use crate::tools::Run;
use crate::tools_uefn::spec::{call, Arg, Simple, Ty};

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("get_project_info", (|args, who| Box::pin(call(&GET_PROJECT_INFO, args, who))) as Run),
        ("get_level_info", |args, who| Box::pin(call(&GET_LEVEL_INFO, args, who))),
    ])
}

const PRETTY: &[Arg] = &[Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") }];

// The bridge's own per-command timeouts (`listener::timeout_for`) apply to both.
static GET_PROJECT_INFO: Simple = Simple { name: "get_project_info", command: "get_project_info", timeout: None, args: PRETTY, params: &[] };
static GET_LEVEL_INFO: Simple = Simple { name: "get_level_info", command: "get_level_info", timeout: None, args: PRETTY, params: &[] };
