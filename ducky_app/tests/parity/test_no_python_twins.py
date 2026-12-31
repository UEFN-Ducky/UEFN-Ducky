"""No panel method the UI port sends to Rust keeps a Python body: a twin can be answered by
the wrong backend or drift from Rust. ``ALLOWED`` holds the twins still waiting for their
deletion; it only shrinks."""

from __future__ import annotations

import re
from pathlib import Path

from frontend.ui_web.panel_api import PanelApi

_SERVER = Path(__file__).resolve().parents[3] / "native_launcher" / "crates" / "server" / "src"

ALLOWED = frozenset("""
cancel_agent coding_agent_login coding_agent_login_cancel coding_agent_login_status coding_agent_login_submit
coding_agent_logout delete_conversation delete_folder detect_coding_agent_cli duckyos_cancel_login duckyos_list_pcs
duckyos_login duckyos_open_site duckyos_revoke_pc duckyos_store_catalog ensure_starter_llm_gateways
gateway_account_status gateway_account_usage get_gateway_usage get_key_status get_models get_models_catalog
group_add_member group_check_lane group_create group_find_or_create group_get_lanes group_invite
group_lane_authorities group_members group_seat_profile group_set_leader group_set_member_lane group_stop
has_any_api_key list_all_conversations list_coding_agents list_running_agents list_uefn_plugins live_overview
load_messages logout_gateway_account move_conversation plan_add_node plan_delete_node plugin_data plugin_live_join
plugin_live_leave plugin_live_member_states plugin_live_set_my_state plugin_live_share plugin_live_shared
plugin_live_status plugin_scope_activity plugin_scope_ask plugin_scope_break plugin_scope_drop plugin_scope_history
plugin_scope_lock plugin_scope_mode plugin_scope_pull plugin_scope_push plugin_scope_resolve plugin_scope_restore
plugin_scope_retry plugin_scope_save_unsent plugin_scope_set plugin_scope_set_all plugin_scope_unlock
plugin_team_overview report_plugin_panel set_muted space_reset_settle
""".split())


def rust_routed() -> set[str]:
    """`rust_methods.txt` plus every `"/__panel_api/<name>"` the UI port's `lib.rs` names."""
    names = {line.strip() for line in (_SERVER / "rust_methods.txt").read_text(encoding="utf-8").splitlines() if line.strip()}
    return names | set(re.findall(r'"/__panel_api/([A-Za-z0-9_]+)"', (_SERVER / "lib.rs").read_text(encoding="utf-8")))


def python_twins(routed: set[str], panel: type, allowed: frozenset[str]) -> list[str]:
    return sorted(name for name in routed & {n for n in dir(panel) if not n.startswith("_")} if name not in allowed)


def test_no_rust_routed_method_keeps_a_python_body() -> None:
    twins = python_twins(rust_routed(), PanelApi, ALLOWED)
    assert not twins, f"Rust serves these, delete their Python PanelApi bodies: {twins}"


def test_a_new_twin_is_caught() -> None:
    class Panel:
        def list_folders(self) -> None: ...

    assert python_twins({"list_folders", "x"}, Panel, frozenset()) == ["list_folders"]
    assert python_twins({"list_folders"}, Panel, frozenset({"list_folders"})) == []
