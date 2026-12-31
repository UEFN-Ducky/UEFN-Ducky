"""Folders, conversations, groups, stop. Mixin for PanelApi.

Each method is a plain function in ``frontend.ui_web.panel_chats`` that takes the PanelApi
as ``self``.
"""

from __future__ import annotations

from frontend.ui_web.panel_chats import conversations, folders, groups, messages, send
from frontend.ui_web.panel_chats.messages import TOOL_RESULT_CAP, _cap_tool_results  # noqa: F401
from frontend.ui_web.panel_chats.groups import _copy_name, _leader_agent_ok  # noqa: F401
from frontend.ui_web.panel_chats.conversations import _conversation_row  # noqa: F401
from frontend.ui_web.panel_chats.folders import _FOLDER_WRITE_LOCK, GLOBAL_SLUG  # noqa: F401


class PanelApiChatsMixin:
    # Ducky-Backend serves the chat methods. These stay for the Python callers still running
    # in --backend: the sync reads (ducky_sync), the workflow runner
    # (automations/runner.py), the plan hooks' lane hand-over and seat invites, and the
    # Python MCP team tools. They go when those move to Rust.

    # -- folders and chat placement (panel_chats/folders.py) --------------------
    _one_list = staticmethod(folders._one_list)
    list_all_conversations = folders.list_all_conversations
    _sidebar_context_tokens = staticmethod(folders._sidebar_context_tokens)
    _conversation_sidebar_row = staticmethod(folders._conversation_sidebar_row)
    _folder_root = folders._folder_root
    delete_folder = folders.delete_folder
    _chat_root = folders._chat_root
    move_conversation = folders.move_conversation
    delete_conversation = folders.delete_conversation
    _layout_project_root = staticmethod(folders._layout_project_root)

    # -- one chat's setup (panel_chats/conversations.py) ------------------------
    set_muted = conversations.set_muted

    # -- groups, rosters and lanes (panel_chats/groups.py) ----------------------
    group_create = groups.group_create
    _group_create_locked = groups._group_create_locked
    group_find_or_create = groups.group_find_or_create
    group_seat_profile = groups.group_seat_profile
    _agent_api_key_refusal = staticmethod(groups._agent_api_key_refusal)
    group_invite = groups.group_invite
    group_set_leader = groups.group_set_leader
    group_add_member = groups.group_add_member
    _leads_home_group = staticmethod(groups._leads_home_group)
    _lane_row_in_other_group = staticmethod(groups._lane_row_in_other_group)
    _save_roster = staticmethod(groups._save_roster)
    group_set_member_lane = groups.group_set_member_lane
    group_lane_authorities = groups.group_lane_authorities
    group_get_lanes = groups.group_get_lanes
    group_check_lane = groups.group_check_lane
    group_members = groups.group_members
    _filed_with_group = staticmethod(groups._filed_with_group)
    group_stop = groups.group_stop

    # -- messages and context (panel_chats/messages.py) -------------------------
    load_messages = messages.load_messages

    # -- stop (panel_chats/send.py) ---------------------------------------------
    cancel_agent = send.cancel_agent
    list_running_agents = send.list_running_agents
