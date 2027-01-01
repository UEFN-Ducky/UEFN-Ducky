//! Who may write where in a team: `ducky_group_get_lanes` and `ducky_group_set_lane`.

use std::sync::Arc;

use serde_json::{json, Value};

use super::{app, caller, fields, ok, trimmed, Out};
use crate::agent::teams::{self, seats};
use crate::api::Api;
use crate::store::pyjson::pystr;
use crate::tools::core::arg_bool;

pub(super) async fn group_get_lanes(args: &Value, _who: &Value) -> Out {
    ok("group_get_lanes", teams::group_get_lanes(app()?, fields([("group_id", json!(trimmed(args, "group_id")))])).await?)
}

/// `_require_lane_authority`: the person, the group's leader or the leader of a group it is
/// nested in. The caller's id ("" = the person).
pub(super) async fn lane_authority(api: &Arc<Api>, group_id: &str, who: &Value) -> Result<String, String> {
    let me = caller(who);
    if me.is_empty() {
        return Ok(String::new());
    }
    let listed = seats::group_lane_authorities(Arc::clone(api), fields([("group_id", json!(group_id.trim()))])).await?;
    let authorities: Vec<String> = listed.as_array().into_iter().flatten().map(pystr).collect();
    if authorities.contains(&me) {
        return Ok(me);
    }
    let leader = authorities.first().cloned().unwrap_or_default();
    let ask = if leader.is_empty() { "This group has no leader yet.".to_string() } else { format!("Ask the leader (chat {leader}) in the group chat.") };
    Err(format!("Only the group leader (or the user) can set write lanes. {ask}"))
}

pub(super) async fn group_set_lane(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let group_id = trimmed(args, "group_id");
    let me = lane_authority(&api, &group_id, who).await?;
    let sent = fields([
        ("group_id", json!(group_id)),
        ("member_conv_id", json!(trimmed(args, "member_conv_id"))),
        ("write_allowed", args.get("write_allowed").cloned().unwrap_or(Value::Null)),
        ("force", json!(arg_bool(args, "force"))),
        ("set_by", json!(if me.is_empty() { "user".to_string() } else { me })),
    ]);
    ok("group_set_member_lane", seats::group_set_member_lane(api, sent).await?)
}
