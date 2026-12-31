//! The panel's calls (`/__panel_api/<method>`) and the events its windows poll.
//!
//! [`methods`] is the route table: a method is answered here once it is in it, and by the
//! Python backend until then.

mod chat_doc;
pub mod account;
pub mod app_info;
pub mod browser_sites;
pub mod browser_store;
pub mod browser_vault_box;
pub mod browser_vault_guard;
pub mod chats;
pub mod file_history;
pub mod file_kinds;
pub mod health;
pub mod maintenance;
pub mod plugin_store;
// Its own folder (`src/port_more`), declared here so `lib.rs` stays as it is.
#[path = "../port_more/mod.rs"]
pub mod port_more;
pub mod privacy;
pub mod project_files;
pub mod project_paths;
pub mod push;
pub mod reports;
pub mod router;
pub mod settings;
pub mod shared;
pub mod site;
pub mod socket_watch;
pub mod update;
pub mod usage;
/// The app's own usage events by the name Python gives them (`frontend/usage_events.py`).
pub use usage::app_events as usage_events;
pub mod verse;

use std::collections::HashMap;

pub use router::{Api, Method, Reach};

/// A random id as Python's `uuid.uuid4()` prints one.
pub(crate) fn uuid4() -> String {
    use aes_gcm::aead::rand_core::RngCore;
    let mut bytes = [0u8; 16];
    aes_gcm::aead::OsRng.fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// Every method this backend answers, by its name in `api_contract.json`: this table,
/// then each area's own `methods()`, then the `port_*` tables. Bridge jobs, workflow steps
/// and Ducky Link look names up here, so a table left out answers "unknown method" there
/// (setup's `ensure_starter_llm_gateways` bridge job did).
pub fn methods() -> HashMap<&'static str, Method> {
    let mut all = area_methods();
    // ponytail: a name two tables give keeps the first copy (the areas', then this order) and
    // says so; the duplicate's owner deletes theirs.
    let ports = [
        crate::port_automations::methods(),
        crate::port_mcp::methods(),
        crate::port_models::methods(),
        crate::port_window::methods(),
    ];
    for area in ports {
        for (name, method) in area {
            if all.contains_key(name) {
                eprintln!("method {name} is in two tables: the first one answers");
            } else {
                all.insert(name, method);
            }
        }
    }
    all
}

/// This table, then each area's own `methods()`. A name two tables give panics at start.
fn area_methods() -> HashMap<&'static str, Method> {
    let mut all = own_methods();
    let areas: [(&str, fn() -> HashMap<&'static str, Method>); 26] = [
        ("browser_sites", browser_sites::methods),
        ("files", crate::files::methods),
        ("ducky_link", crate::ducky_link::methods),
        ("notify", crate::notify::methods),
        ("tools_web", crate::tools_web::methods),
        ("search", crate::search::methods),
        ("skills", crate::skills::methods),
        ("mcp", crate::mcp::methods),
        ("bridge", crate::bridge::methods),
        ("tools", crate::tools::methods),
        ("agent", crate::agent::methods),
        ("workflows", crate::workflows::methods),
        ("terminals", crate::terminals::methods),
        ("sandbox", crate::sandbox::methods),
        ("voice", crate::voice::methods),
        ("plugins", crate::plugins::methods),
        ("panel_rest", crate::panel_rest::methods),
        ("panel_chats", crate::panel_chats::methods),
        ("panel_misc", crate::panel_misc::methods),
        ("tools_ext", crate::tools_ext::methods),
        ("agent_host", crate::agent_host::methods),
        ("app_services", crate::app_services::methods),
        ("team_sync", crate::team_sync::methods),
        ("live", crate::live::methods),
        ("sources", crate::sources::methods),
        ("port_more", port_more::methods),
    ];
    let mut owner: HashMap<&'static str, &str> = all.keys().map(|name| (*name, "api")).collect();
    for (area, area_methods) in areas {
        for (name, method) in area_methods() {
            if let Some(first) = owner.insert(name, area) {
                panic!("method {name} is given by both {first} and {area}");
            }
            all.insert(name, method);
        }
    }
    all
}

fn own_methods() -> HashMap<&'static str, Method> {
    use app_info::{file_drop, fonts, picker};
    use crate::panel_rest::os;
    macro_rules! table {
        ($($module:ident :: $name:ident => $reach:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($module::$name(api, args)), reach: Reach::$reach }),)*])
        };
    }
    table! {
        settings::get_settings => Anyone,
        settings::get_appearance => Anyone,
        settings::save_appearance => Anyone,
        settings::push_appearance_live => Anyone,
        settings::save_appearance_profile => Anyone,
        settings::load_appearance_profile => Anyone,
        settings::rename_appearance_profile => Anyone,
        settings::delete_appearance_profile => Anyone,
        settings::update_active_appearance_profile => Anyone,
        chats::list_folders => Anyone,
        chats::list_conversations => Anyone,
        chats::list_all_conversations => Anyone,
        chats::list_conversations_for_file => Anyone,
        chats::create_folder => Anyone,
        chats::rename_folder => Anyone,
        chats::rename_conversation => Anyone,
        chats::set_muted => Anyone,
        chats::delete_folder => Anyone,
        chats::delete_conversation => Anyone,
        chats::move_conversation => Anyone,
        chats::apply_sidebar_layout => Anyone,
        chats::group_set_leader => Anyone,
        chats::group_remove => Anyone,
        chats::load_chat_turns => Anyone,
        chats::load_messages => Anyone,
        chats::load_tool_result => Anyone,
        chats::load_tool_file_edits => Anyone,
        chats::list_local_chats => Anyone,
        chats::adopt_local_chats => Anyone,
        chats::delete_local_chats => Anyone,
        project_files::list_project_files => Anyone,
        project_files::list_workspace_roots => Anyone,
        project_files::list_project_file_paths => Anyone,
        project_files::read_project_file => Anyone,
        project_files::classify_project_file => Anyone,
        project_files::project_file_media_url => Anyone,
        project_files::stat_project_file => Anyone,
        project_files::fingerprint_project_dirs => Anyone,
        plugin_store::list_uefn_plugins => Anyone,
        plugin_store::duckyos_store_versions => Anyone,
        plugin_store::duckyos_store_catalog => Anyone,
        app_info::get_version => Anyone,
        app_info::get_app_patch_notes => Anyone,
        app_info::get_whats_new => Anyone,
        app_info::mark_whats_new_seen => Anyone,
        app_info::get_install_info => Anyone,
        update::get_app_update_status => Anyone,
        update::run_network_test => Anyone,
        update::get_auto_update_status => Anyone,
        update::report_update_ui => Window,
        update::check_auto_update_now => Anyone,
        update::apply_auto_update_now => Window,
        update::get_update_progress => Anyone,
        update::apply_update => Anyone,
        update::cancel_update => Anyone,
        update::launch_uninstall => ThisPc,
        fonts::cache_font => Anyone,
        // The launcher's drop: real paths from this PC's window copied into the project.
        file_drop::file_drop_import => Window,
        // The launcher, just before it reloads a crashed page: that page gets its tabs back.
        os::window_crash_reload => Window,
        // Python lets any caller queue it; the next picker answers with these files, so only this PC.
        picker::queue_file_pick => ThisPc,
        account::duckyos_get_status => Anyone,
        account::duckyos_list_pcs => Anyone,
        account::duckyos_revoke_pc => Anyone,
        account::duckyos_login => Anyone,
        account::duckyos_cancel_login => Anyone,
        account::duckyos_open_site => Anyone,
        usage::usage_track => Anyone,
        health::ducky_health_snapshot => ThisPc,
        health::ducky_self_care_run => ThisPc,
        maintenance::appdata_overview => Anyone,
        maintenance::appdata_children => Anyone,
        // Deletes in App Data and the crash report send: this PC's pages only.
        maintenance::appdata_clear => ThisPc,
        maintenance::appdata_delete => ThisPc,
        maintenance::appdata_sweep => Anyone,
        maintenance::appdata_projects => Anyone,
        maintenance::appdata_delete_project => ThisPc,
        maintenance::appdata_clear_caches => Anyone,
        maintenance::appdata_open => ThisPc,
        reports::crash_reports => Anyone,
        reports::crash_report_send => ThisPc,
        reports::crash_report_delete => Anyone,
        reports::report_ui_error => Anyone,
        reports::report_ui_crash => Anyone,
        verse::is_verse_editor_enabled => Anyone,
        verse::load_verse_diagnostics_cache => Anyone,
        verse::save_verse_file_cache => Anyone,
        verse::scan_verse_diagnostics => Anyone,
        verse::stop_verse_diagnostics_scan => Anyone,
        verse::connect_verse_workflow => Anyone,
        verse::disconnect_verse_workflow => Anyone,
        verse::get_verse_workflow_status => Anyone,
        verse::compile_verse_project => Anyone,
        verse::push_verse_changes => Anyone,
        verse::get_urc_status => Anyone,
        verse::urc_commit => Anyone,
        verse::urc_push => Anyone,
        verse::get_verse_lsp_status => ThisPc,
        verse::start_verse_lsp => ThisPc,
        verse::stop_verse_lsp => ThisPc,
        file_history::list_file_history => Anyone,
        file_history::read_file_history_entry => Anyone,
        file_history::snapshot_file_history => Anyone,
        file_history::record_external_file_change => Anyone,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_method_here_is_in_the_contract() {
        // Rust-only: the workflow runner's own call (agent_host::play), the plugin host's
        // `get_editor_state`, the launcher's crash reload (Python's window called
        // `mark_crash_reload` in its own process) and a team's place in the queue
        // (panel_chats::seat_queue); PanelApi has no such methods, so api_contract.json
        // (generated from PanelApi) can't list them.
        const RUST_ONLY: [&str; 4] = ["workflow_uefn_step", "get_editor_state", "window_crash_reload", "seat_queue_status"];
        let missing: Vec<&str> = super::methods().into_keys().filter(|name| !RUST_ONLY.contains(name) && !super::router::in_contract(name)).collect();
        assert!(missing.is_empty(), "not in api_contract.json: {missing:?}");
        assert!(super::router::in_contract("get_settings"));
    }
}
