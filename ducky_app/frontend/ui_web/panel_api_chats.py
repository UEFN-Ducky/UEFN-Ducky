"""Folders, conversations, groups, profiles, duckies, send/cancel. Mixin for PanelApi — methods stay on the PyWebView JS object.

Each method is a plain function in ``frontend.ui_web.panel_chats`` that takes the PanelApi
as ``self``; binding it here keeps its name and signature on the JS API.
"""

from __future__ import annotations

from frontend.ui_web.panel_chats import conversations, folders, groups, messages, send, voice
from frontend.ui_web.panel_chats.send import _sync_composer_selection  # noqa: F401
from frontend.ui_web.panel_chats.messages import TOOL_RESULT_CAP, _cap_tool_results  # noqa: F401
from frontend.ui_web.panel_chats.groups import _copy_name, _leader_agent_ok  # noqa: F401
from frontend.ui_web.panel_chats.conversations import _conversation_row  # noqa: F401
from frontend.ui_web.panel_chats.folders import _FOLDER_WRITE_LOCK, GLOBAL_SLUG  # noqa: F401


class PanelApiChatsMixin:
    # Ducky-Backend serves the chat methods. These stay for the Python callers still running
    # in --backend: the website/sync reads (remote_snapshot, ducky_sync), the workflow runner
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

    # -- send and stop (panel_chats/send.py) ------------------------------------
    send_message = send.send_message
    run_held_messages = send.run_held_messages
    held_for_model = send.held_for_model
    continue_interrupted = send.continue_interrupted
    resend_last_user_message = send.resend_last_user_message
    rewind_to_message = send.rewind_to_message
    cancel_agent = send.cancel_agent
    steer_message = send.steer_message
    list_running_agents = send.list_running_agents
    wait_for_agent_idle = send.wait_for_agent_idle

    # -- voice (panel_chats/voice.py) -------------------------------------------
    voice_whisper_installed = voice.voice_whisper_installed
    voice_whisper_install = voice.voice_whisper_install
    voice_whisper_transcribe = voice.voice_whisper_transcribe
    voice_transcribe_audio = voice.voice_transcribe_audio
    voice_create_realtime_token = voice.voice_create_realtime_token
    voice_win_tts_start = voice.voice_win_tts_start
    voice_win_tts_voices_start = voice.voice_win_tts_voices_start
    voice_win_tts_poll = voice.voice_win_tts_poll
    voice_win_stt_prewarm = voice.voice_win_stt_prewarm
    voice_win_stt_start = voice.voice_win_stt_start
    voice_win_stt_poll = voice.voice_win_stt_poll
    voice_win_stt_stop = voice.voice_win_stt_stop
    voice_win_stt_cancel = voice.voice_win_stt_cancel
    voice_open_windows_settings = voice.voice_open_windows_settings
    voice_summarize_reply = voice.voice_summarize_reply
