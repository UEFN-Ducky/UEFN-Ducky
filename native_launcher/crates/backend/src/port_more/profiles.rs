//! The Duckies editor's catalog (`get_agent_profile_editor_catalog`): the skill packs, the
//! default deny-list and every tool group a ducky can be given. Never waits on the plugin
//! host's load: until it has loaded, the desktop plugins' rows are left out and
//! `plugins_loading` is true (the panel asks again on `uefn_plugins_changed`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::json;

use super::{Fields, Out};
use crate::agent::turn::categories::{builtin_group_rows, enabled_builtin_group_ids};
use crate::api::Api;
use crate::mcp::servers;
use crate::plugins::panel_methods::{forward, Route};
use crate::port_mcp::Desktop;
use crate::store::pyjson::pystr;

/// `port_mcp`'s `Desktop::read`, from its public parts.
/// ponytail: a copy of that private reader; make it `pub(crate)` there and call it instead.
async fn desktop(api: &Arc<Api>) -> Desktop {
    let listed = crate::api::plugin_store::list_uefn_plugins(Arc::clone(api), Fields::new()).await.ok();
    let installed = listed.and_then(|v| v["plugins"].as_array().cloned()).unwrap_or_default();
    let Some(pool) = crate::plugins::pool() else { return Desktop { installed, ..Default::default() } };
    let contrib = forward(Arc::clone(api), "get_uefn_plugin_contributions", Route::Every, Fields::new()).await.unwrap_or_default();
    let mut registered: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for row in pool.list_tools().await {
        if let (Some(pid), Some(name)) = (row["plugin"].as_str().filter(|p| !p.is_empty()), row["name"].as_str()) {
            registered.entry(pid.to_string()).or_default().insert(name.to_string());
        }
    }
    Desktop { ready: contrib["ok"] == true, agent_tools: contrib["agent_tools"].as_object().cloned().unwrap_or_default(), installed, registered }
}

pub(super) async fn get_agent_profile_editor_catalog(api: Arc<Api>, _args: Fields) -> Out {
    let settings = crate::api::settings::load(&api).await?;
    let version = crate::api::site::app_version().to_string();
    let (installed, packs) = crate::skills::on_pass(&api, move |pass| {
        let _ = crate::skills::seeding::seed_skill_packs(pass, false, &version);
        (pass.list_pack_ids(), crate::skills::catalog::list_skill_packs(pass, false))
    })
    .await?;
    let sel = crate::skills::selection::merge(None, None, Some(settings.get("default_disabled_packs")), &installed);
    let disabled: Vec<String> = settings.get("disabled_builtin_toolsets").as_array().into_iter().flatten().map(pystr).collect();
    let store = api.repos.store().await.map_err(|e| e.0)?;
    let mut tools = builtin_group_rows(&disabled);
    tools.extend(servers::list(store).await?);
    let desktop = desktop(&api).await;
    let (default_tool_ids, loading) = if desktop.ready {
        let rows = desktop.agent_tool_rows(&api.repos.data_dir().join("uefn_plugins"));
        let ids = crate::tools::groups::available(&rows).await.ids();
        tools.extend(rows);
        (ids, false)
    } else {
        let mut ids: Vec<String> = enabled_builtin_group_ids(&disabled).into_iter().map(String::from).collect();
        ids.extend(servers::enabled_ids(&servers::load(store).await?));
        (ids, true)
    };
    Ok(json!({
        "packs": packs,
        "default_disabled_packs": sel.disabled_packs,
        "default_disabled_tool_ids": [],
        "default_enabled_packs": sel.enabled_packs(&installed),
        "default_enabled_subskills": {},
        "tools": tools,
        "default_tool_ids": default_tool_ids,
        "plugins_loading": loading,
    }))
}
