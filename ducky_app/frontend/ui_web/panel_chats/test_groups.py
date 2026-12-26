"""panel_chats.groups: seat names, leaders and refusals on chats that are not groups."""

from __future__ import annotations

from types import SimpleNamespace

import frontend.ui_web.panel_api as _pa
from frontend.ui_web.panel_api_chats import PanelApiChatsMixin
from frontend.ui_web.panel_chats import groups


def test_a_second_seat_gets_the_next_free_copy_name():
    members = [{"name": "Verse Coder"}, {"ducky_name": "Verse Coder 2"}]
    assert groups._copy_name({"name": "Verse Coder"}, members) == "Verse Coder 3"
    assert groups._copy_name({}, []) == "Ducky 2"


def test_a_member_counts_where_it_is_filed(monkeypatch):
    hub = SimpleNamespace(is_group=True)
    monkeypatch.setattr(_pa, "load_conversation", lambda cid: hub if cid == "other-team" else None)
    assert groups._filed_with_group(SimpleNamespace(parent_conv_id="g"), "g")
    assert groups._filed_with_group(SimpleNamespace(parent_conv_id="other-team"), "g")
    assert not groups._filed_with_group(SimpleNamespace(parent_conv_id="gone"), "g")


def test_group_stop_cancels_the_members_but_not_the_lead(monkeypatch) -> None:
    """Stop team stops the members, never the team's lead."""
    from frontend.ui_web import group_orchestrator
    from frontend.ui_web.agent_turns.testing import patch_turns
    from frontend.ui_web.chats import conversations as chat_convs

    team = SimpleNamespace(id="team", is_group=True, leader_conv_id="lead")
    rows = [{"member_conv_id": "lead"}, {"member_conv_id": "a"}, {"member_conv_id": "b"}]
    monkeypatch.setattr(chat_convs, "load_conversation", lambda cid, **kw: team if cid == "team" else None)
    monkeypatch.setattr(group_orchestrator, "is_group_conversation", lambda conv: conv.is_group)
    monkeypatch.setattr(group_orchestrator, "group_and_nested_ids", lambda gid: [gid])
    monkeypatch.setattr(group_orchestrator, "group_members", lambda conv: rows)
    monkeypatch.setattr(group_orchestrator, "cancel_group_run", lambda gid: None)
    patch_turns(monkeypatch, "is_agent_running", lambda cid: True)
    api = PanelApiChatsMixin()
    cancelled: list[str] = []
    api.cancel_agent = cancelled.append
    res = api.group_stop("team")
    assert cancelled == ["a", "b"]
    assert {k: res[k] for k in ("ok", "stopped", "groups", "stopped_ids")} == {
        "ok": True, "stopped": 2, "groups": 1, "stopped_ids": ["a", "b"]}
    assert api.group_stop("a")["ok"] is False  # not a group


def test_an_api_key_chat_is_refused_to_agents(monkeypatch):
    from frontend import favorite_models

    conv = SimpleNamespace(title="Paid", coding_agent="ducky", provider="openai", model="gpt")
    monkeypatch.setattr(_pa, "load_conversation", lambda cid: conv)
    monkeypatch.setattr(favorite_models, "billing_kind", lambda *a: "api_key")
    monkeypatch.setattr(_pa.PanelSettings, "load", staticmethod(lambda: SimpleNamespace(agent_api_keys=[])))
    assert "API key" in groups._agent_api_key_refusal("c")
    monkeypatch.setattr(_pa.PanelSettings, "load", staticmethod(lambda: SimpleNamespace(agent_api_keys=["OpenAI"])))
    assert groups._agent_api_key_refusal("c") == ""


def _fake_group_store(monkeypatch, *, lands: bool):
    """A store where a group save lands (or never does), recording each save's wait."""
    folders: list = []
    stored: dict = {}
    waits: list = []

    def create_folder(name, parent, root, group_hub_id=""):
        folder = SimpleNamespace(id="f-new", name=name, parent_id=parent, group_hub_id=group_hub_id)
        folders.append(folder)
        return folder

    def create_conversation(settings, folder_id, **kw):
        return SimpleNamespace(id=kw["conv_id"], title=kw["title"], folder_id=folder_id,
                               is_group=False, parent_conv_id="", leader_conv_id="", group_members=[])

    def save_conversation(conv, root=None, *, wait=False, full=False):
        waits.append(wait)
        if lands:
            stored[conv.id] = SimpleNamespace(**vars(conv))

    monkeypatch.setattr(_pa, "create_folder", create_folder)
    monkeypatch.setattr(_pa, "create_conversation", create_conversation)
    monkeypatch.setattr(_pa, "save_conversation", save_conversation)
    monkeypatch.setattr(_pa, "load_conversation", lambda cid, project_root=None: stored.get(cid))
    monkeypatch.setattr(_pa, "load_folders", lambda root=None: list(folders))
    monkeypatch.setattr(_pa, "default_bundled_style", lambda: "classic")
    monkeypatch.setattr(_pa, "notify_chats_changed", lambda *a, **kw: None)
    from frontend.ui_web.chats import folders as folder_store

    monkeypatch.setattr(folder_store, "save_folders", lambda fs, root=None: folders.__setitem__(slice(None), fs))
    return folders, stored, waits


def test_a_new_group_is_written_before_it_answers_so_a_seat_call_finds_it(monkeypatch):
    # Nov 5 2026: ducky_group_create said ok, then ducky_spawn_chat into it said "not a group hub".
    folders, stored, waits = _fake_group_store(monkeypatch, lands=True)
    res = groups._group_create_locked(PanelApiChatsMixin(), "Release X", "", SimpleNamespace(), None, False)
    assert res["ok"] and stored[res["id"]].is_group and waits[-1] is True
    assert [f.id for f in folders] == ["f-new"]


def test_a_group_whose_save_never_lands_answers_not_ok_and_leaves_no_folder(monkeypatch):
    folders, stored, _ = _fake_group_store(monkeypatch, lands=False)
    res = groups._group_create_locked(PanelApiChatsMixin(), "Release X", "", SimpleNamespace(), None, False)
    assert not res["ok"] and "not saved" in res["error"] and folders == [] and stored == {}


def test_a_seat_call_right_after_create_finds_the_group_by_its_id_and_by_its_folder(monkeypatch):
    from backend.tools.panel import ducky_panel
    from frontend.ui_web.chats import saves

    folders, stored, _ = _fake_group_store(monkeypatch, lands=True)
    res = groups._group_create_locked(PanelApiChatsMixin(), "Release X", "", SimpleNamespace(), None, False)
    monkeypatch.setattr(ducky_panel, "_project_root", lambda: "")
    monkeypatch.setattr(ducky_panel, "load_conversation", lambda cid, project_root=None: stored.get(cid))
    monkeypatch.setattr(ducky_panel, "load_folders", lambda root=None: list(folders))
    monkeypatch.setattr(saves, "flush_chat_saves", lambda *a, **kw: True)
    assert ducky_panel._resolve_group_hub_id(group_id=res["id"]) == res["id"]
    assert ducky_panel._resolve_group_hub_id(folder_id=res["folder_id"]) == res["id"]


def test_group_seat_profile_reuse_updates_model_and_thinking(monkeypatch):
    from frontend.favorite_models import ResolveOk
    from frontend.ui_web import group_orchestrator
    from frontend.ui_web.agent_turns.testing import patch_turns

    conv = SimpleNamespace(
        id="m1", title="Dev", folder_id="f1", coding_agent="codex", model="gpt-5",
        provider="", thinking_effort="off", settings_edited=1.0,
    )
    group = SimpleNamespace(
        id="hub", title="Team", folder_id="f1", is_group=True, leader_conv_id="lead",
        group_members=[{"member_conv_id": "m1", "profile_id": "developer", "name": "Dev", "model": "codex:gpt-5", "coding_agent": "codex"}],
    )
    saved: list = []
    roster_saved: list = []

    monkeypatch.setattr(_pa, "load_conversation", lambda cid: group if cid == "hub" else (conv if cid == "m1" else None))
    monkeypatch.setattr(_pa, "save_conversation", lambda c, *a, **kw: saved.append(c))
    monkeypatch.setattr(_pa, "notify_chats_changed", lambda *a, **kw: None)
    monkeypatch.setattr(_pa.PanelSettings, "load", staticmethod(lambda: SimpleNamespace(agent_api_keys=[], default_model="")))
    monkeypatch.setattr(
        _pa,
        "resolve_model_selection",
        lambda favs, settings: ResolveOk(
            coding_agent="claude_code",
            model="claude-opus-4-6",
            provider="",
            selection=SimpleNamespace(qualified="claude_code:claude-opus-4-6"),
        ),
    )
    monkeypatch.setattr(group_orchestrator, "group_members", lambda g: list(g.group_members))
    patch_turns(monkeypatch, "is_agent_running", lambda cid: False)

    from frontend import agent_profiles
    monkeypatch.setattr(agent_profiles, "get_agent_profile", lambda pid: {"id": "developer", "name": "Developer"})

    api = PanelApiChatsMixin()
    api._save_roster = lambda g, rows: roster_saved.append(rows) or rows
    res = api.group_seat_profile("hub", "developer", model="claude_code:claude-opus-4-6", thinking="high", for_agent=True)
    assert res["ok"] is True and res["reused"] is True
    assert res["thinking"] == "high"
    assert res["member"]["thinking"] == "high"
    assert res["member"]["model"] == "claude_code:claude-opus-4-6"
    assert conv.coding_agent == "claude_code" and conv.model == "claude-opus-4-6"
    assert conv.thinking_effort == "high" and conv.settings_edited > 1.0
    assert saved and roster_saved


def test_set_conversation_thinking_effort_stamps_settings_edited(monkeypatch):
    from frontend.ui_web.panel_api_settings import PanelApiSettingsMixin

    conv = SimpleNamespace(id="c1", thinking_effort="off", settings_edited=1.0)
    saved: list = []
    monkeypatch.setattr(_pa, "load_conversation", lambda cid: conv if cid == "c1" else None)
    monkeypatch.setattr(_pa, "save_conversation", lambda c, *a, **kw: saved.append(c))
    res = PanelApiSettingsMixin().set_conversation_thinking_effort("c1", "max")
    assert res == {"ok": True, "thinking_effort": "max"}
    assert conv.thinking_effort == "max" and conv.settings_edited > 1.0 and saved == [conv]
