//! `verse/umg.py`'s Widget Blueprint Verse field tools: `add_verse_field` always sends a list
//! of event parameters; `edit_verse_field` sends only what was given (unset values stay).

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::Run;
use crate::tools_uefn::spec::{call, params, send, Arg, Simple, Ty, R, V};

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("add_verse_field", (|a, w| Box::pin(add_verse_field(a, w))) as Run),
        ("edit_verse_field", |a, w| Box::pin(call(&EDIT_VERSE_FIELD, a, w))),
    ])
}

const PRETTY: Arg = Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") };

static ADD_VERSE_FIELD: Simple = Simple {
    name: "add_verse_field",
    command: "add_verse_field",
    timeout: None,
    args: &[
        Arg { name: "widget_path", ty: Ty::Str, nullable: false, default: None },
        Arg { name: "field_name", ty: Ty::Str, nullable: false, default: None },
        Arg { name: "field_type", ty: Ty::Str, nullable: false, default: None },
        Arg { name: "default_value", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "event_parameters", ty: Ty::ListStr, nullable: true, default: Some("null") },
        Arg { name: "mutable", ty: Ty::Bool, nullable: false, default: Some("true") },
        Arg { name: "visibility", ty: Ty::Str, nullable: false, default: Some("\"public\"") },
        PRETTY,
    ],
    params: &[
        ("widget_path", V::Arg("widget_path"), R::Always),
        ("field_name", V::Arg("field_name"), R::Always),
        ("field_type", V::Arg("field_type"), R::Always),
        ("default_value", V::Arg("default_value"), R::Always),
        ("event_parameters", V::Arg("event_parameters"), R::Always),
        ("mutable", V::Arg("mutable"), R::Always),
        ("visibility", V::Arg("visibility"), R::Always),
    ],
};

/// `list(event_parameters or [])`: no parameters is an empty list, never null.
async fn add_verse_field(args: Value, identity: Value) -> Value {
    let row = &ADD_VERSE_FIELD;
    let out = async {
        let mut sent = params(row, &args)?;
        if sent["event_parameters"].is_null() {
            sent["event_parameters"] = json!([]);
        }
        Ok(tool_json(&send(&identity, row.command, &sent, row.timeout).await?, arg_bool(&args, "pretty")))
    };
    answer(row.name, out.await)
}

static EDIT_VERSE_FIELD: Simple = Simple {
    name: "edit_verse_field",
    command: "edit_verse_field",
    timeout: None,
    args: &[
        Arg { name: "widget_path", ty: Ty::Str, nullable: false, default: None },
        Arg { name: "field_name", ty: Ty::Str, nullable: false, default: None },
        Arg { name: "field_type", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "default_value", ty: Ty::Str, nullable: true, default: Some("null") },
        Arg { name: "event_parameters", ty: Ty::ListStr, nullable: true, default: Some("null") },
        Arg { name: "mutable", ty: Ty::Bool, nullable: true, default: Some("null") },
        Arg { name: "visibility", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "new_name", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        PRETTY,
    ],
    params: &[
        ("widget_path", V::Arg("widget_path"), R::Always),
        ("field_name", V::Arg("field_name"), R::Always),
        ("field_type", V::Arg("field_type"), R::Always),
        ("visibility", V::Arg("visibility"), R::Always),
        ("new_name", V::Arg("new_name"), R::Always),
        ("default_value", V::Arg("default_value"), R::IfNotNone),
        ("event_parameters", V::Arg("event_parameters"), R::IfNotNone),
        ("mutable", V::Arg("mutable"), R::IfNotNone),
    ],
};
