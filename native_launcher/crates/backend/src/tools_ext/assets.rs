//! `uefn/assets.py`'s tools that are more than one send: `list_assets` and `search_assets`
//! refuse the Content Drawer's "Fortnite" gallery, which is no Asset Registry mount.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::Run;
use crate::tools_uefn::spec::{params, send, Arg, Simple, Ty, R, V};

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("list_assets", (|args, who| Box::pin(gallery_checked(&LIST_ASSETS, args, who))) as Run),
        ("search_assets", |args, who| Box::pin(gallery_checked(&SEARCH_ASSETS, args, who))),
    ])
}

const PRETTY: Arg = Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") };

static LIST_ASSETS: Simple = Simple {
    name: "list_assets",
    command: "list_assets",
    timeout: None,
    args: &[
        Arg { name: "directory", ty: Ty::Str, nullable: false, default: Some("\"/Game/\"") },
        Arg { name: "recursive", ty: Ty::Bool, nullable: false, default: Some("true") },
        Arg { name: "class_filter", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "offset", ty: Ty::Int, nullable: false, default: Some("0") },
        Arg { name: "limit", ty: Ty::Int, nullable: true, default: Some("200") },
        Arg { name: "fields", ty: Ty::ListStr, nullable: true, default: Some("null") },
        PRETTY,
    ],
    params: &[
        ("directory", V::Arg("directory"), R::Always),
        ("recursive", V::Arg("recursive"), R::Always),
        ("class_filter", V::Arg("class_filter"), R::Always),
        ("offset", V::Arg("offset"), R::Always),
        ("limit", V::Arg("limit"), R::IfNotNone),
        ("fields", V::Arg("fields"), R::IfTruthy),
    ],
};

static SEARCH_ASSETS: Simple = Simple {
    name: "search_assets",
    command: "search_assets",
    timeout: None,
    args: &[
        Arg { name: "search", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "class_name", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "directory", ty: Ty::Str, nullable: false, default: Some("\"/Game/\"") },
        Arg { name: "recursive", ty: Ty::Bool, nullable: false, default: Some("true") },
        Arg { name: "offset", ty: Ty::Int, nullable: false, default: Some("0") },
        Arg { name: "limit", ty: Ty::Int, nullable: true, default: Some("50") },
        Arg { name: "fields", ty: Ty::ListStr, nullable: true, default: Some("null") },
        PRETTY,
    ],
    params: &[
        ("search", V::Arg("search"), R::Always),
        ("class_name", V::Arg("class_name"), R::Always),
        ("directory", V::Arg("directory"), R::Always),
        ("recursive", V::Arg("recursive"), R::Always),
        ("offset", V::Arg("offset"), R::Always),
        ("limit", V::Arg("limit"), R::IfNotNone),
        ("fields", V::Arg("fields"), R::IfTruthy),
    ],
};

/// `_fortnite_ui_gallery_hint`: Content Drawer "Fortnite" is a UI gallery, not a mount.
pub fn fortnite_ui_gallery_hint(directory: &str) -> Option<&'static str> {
    let d = directory.trim_end_matches('/').to_lowercase();
    (d == "/fortnite" || d.starts_with("/fortnite/")).then_some(
        "Content Drawer \"Fortnite → Props/Prefabs/Devices\" is a UI gallery, not directory=\"/Fortnite\" (empty). Search under /Game/Creative — e.g. /Game/Creative/BuildingActors/Walls|Floors|Props, /Game/Creative/Sets/<Theme>, /Game/Creative/Devices. Load skill_read_subskill(\"leveldesign\", \"content_catalog\").",
    )
}

async fn gallery_checked(row: &'static Simple, args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let sent = params(row, &args)?;
        let directory = sent["directory"].as_str().unwrap_or_default().to_string();
        if let Some(hint) = fortnite_ui_gallery_hint(&directory) {
            let refused = json!({"error": "invalid_directory", "directory": directory, "hint": hint, "assets": [], "count": 0});
            return Ok(tool_json(&refused, pretty));
        }
        Ok(tool_json(&send(&identity, row.command, &sent, row.timeout).await?, pretty))
    };
    answer(row.name, out.await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_fortnite_gallery_gets_the_hint() {
        for dir in ["/Fortnite", "/fortnite/", "/Fortnite/Props"] {
            assert!(fortnite_ui_gallery_hint(dir).is_some(), "{dir}");
        }
        for dir in ["/Game/", "/FortniteGame", "/Game/Fortnite"] {
            assert!(fortnite_ui_gallery_hint(dir).is_none(), "{dir}");
        }
    }

    #[test]
    fn defaults_match_the_python_signatures() {
        let sent = params(&SEARCH_ASSETS, &json!({"search": "Wall"})).unwrap();
        assert_eq!(sent, json!({"search": "Wall", "class_name": "", "directory": "/Game/", "recursive": true, "offset": 0, "limit": 50}));
        let sent = params(&LIST_ASSETS, &json!({"limit": null, "fields": ["name"]})).unwrap();
        assert_eq!(sent, json!({"directory": "/Game/", "recursive": true, "class_filter": "", "offset": 0, "fields": ["name"]}));
    }
}
