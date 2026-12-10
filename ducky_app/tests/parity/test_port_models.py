"""``port_models`` (and ``group_set_member_model``) against ``panel_api_settings.py``: the
agent's model, usage reports, a plugin's allowed models, listing and removing gateway
accounts, and a chat's agent and model answer and store alike. Temp app data only (the
``rust_store`` fixture), signed out, no plugins: keys are made up and nothing reaches a
provider. The calls that run a gateway plugin's code are forwarded to the plugin host;
``test_plugins_panel_methods.py`` covers that side."""

from __future__ import annotations

import json
from typing import Any

import pytest
from backend.store.repos import chats

from .parity_harness import plain
from .test_panel_chats_send import _flush, _seed, _skip_unless

P = "openai"
_CHAT = ("coding_agent", "model", "provider")


@pytest.fixture
def state(rust_store):
    """``reset()``: no accounts, no keys; ``snapshot()``: accounts.json and every key."""
    from backend.agent import accounts, secrets

    class State:
        @staticmethod
        def reset() -> None:
            accounts._state_path().unlink(missing_ok=True)
            secrets.save_keys({})
            secrets.clear_memory_cache()

        @staticmethod
        def snapshot() -> tuple[dict, dict]:
            secrets.clear_memory_cache()
            path = accounts._state_path()
            data = json.loads(path.read_text(encoding="utf-8")) if path.is_file() else {}
            return data, secrets.load_keys(use_cache=False)

    State.reset()
    yield State
    State.reset()


def _named(value: Any, ids: dict[str, str]) -> Any:
    text = json.dumps(value)
    for real, name in ids.items():
        # Whole strings only: an account id is four hex digits, and "defa" is inside "default".
        text = text.replace(json.dumps(real), json.dumps(name))
    return json.loads(text)


def test_listing_and_removing_accounts_alike(python, rust_store, state) -> None:
    _skip_unless(rust_store, "list_gateway_accounts", "")
    seen = []
    for call in (python.call, rust_store.call):
        state.reset()
        ids: dict[str, str] = {}
        answers = []

        def step(*args: Any) -> Any:
            answer = plain(call(*_named(list(args), {v: k for k, v in ids.items()})))
            answers.append(answer)
            return answer

        ids[step("add_gateway_account", P, "Work", "key")[1]["result"]["id"]] = "<A>"
        ids[step("add_gateway_account", P, "Team", "key")[1]["result"]["id"]] = "<B>"
        for args in (
            ("set_gateway_account_key", P, "<A>", "sk-made-up-a"), ("set_gateway_account", P, "default"),
            ("set_chat_account", "c1", P, "<A>"), ("set_chat_account", "c2", P, "default"),
            ("list_gateway_accounts", P), ("list_gateway_accounts", ""), ("list_gateway_accounts", None),
            ("remove_gateway_account", P, "nope"), ("remove_gateway_account", "", "default"),
            ("remove_gateway_account", P, "default"), ("list_gateway_accounts", P), ("get_chat_account", "c2", P),
            ("remove_gateway_account", P, "<A>"), ("list_gateway_accounts", P), ("get_chat_account", "c1", P),
            ("remove_gateway_account", P, "<B>"), ("list_gateway_accounts", P),
            ("add_gateway_account", P, "Fresh", "key"), ("list_gateway_accounts", P),
        ):  # fmt: skip
            step(*args)
        seen.append((_named(answers, ids), _named(state.snapshot(), ids)))
    assert seen[1] == seen[0]


def test_the_agents_model_saves_alike(python, rust_store) -> None:
    _skip_unless(rust_store, "set_model", "x")
    from backend.store.repos import settings

    def run(call) -> list:
        out = []
        for args in (("gpt-made-up", "openai"), ("other-model",), ("", "")):
            answer = call("set_model", *args)
            settings.reset_for_tests()
            fields = settings.load_fields()
            out.append((answer, fields.get("agent_model"), fields.get("agent_provider")))
        call("set_model", "start", "start")
        return out

    python.call("set_model", "start", "start")
    assert run(rust_store.call) == run(python.call)


@pytest.mark.parametrize("args", [("openai", 7), ("", 0), ("claude_code", 99)])
def test_a_providers_usage_report_is_alike(python, rust_store, args) -> None:
    _skip_unless(rust_store, "get_provider_usage", "", 7)
    assert plain(rust_store.call("get_provider_usage", *args)) == plain(python.call("get_provider_usage", *args))


@pytest.mark.parametrize("args", [("Nobody", "", 7), ("", "no-such-profile", 3)])
def test_a_duckys_usage_report_is_alike(python, rust_store, args) -> None:
    _skip_unless(rust_store, "get_ducky_usage", "", "", 7)
    assert plain(rust_store.call("get_ducky_usage", *args)) == plain(python.call("get_ducky_usage", *args))


@pytest.mark.parametrize("plugin", ["p1", "Bad Id!", ""])
def test_a_plugins_allowed_models_are_alike(python, rust_store, plugin) -> None:
    _skip_unless(rust_store, "get_uefn_plugin_allowed_models", "p1")
    assert plain(rust_store.call("get_uefn_plugin_allowed_models", plugin)) == plain(python.call("get_uefn_plugin_allowed_models", plugin))


def _chat(cid: str) -> dict:
    _flush(cid)
    doc = chats.conv_get(cid, with_messages=False) or {}
    return {name: doc.get(name) for name in _CHAT}


def test_a_chats_agent_and_model_set_alike(python, rust_store) -> None:
    _skip_unless(rust_store, "set_conversation_coding_agent", "nope", "ducky")
    steps = [
        ("set_conversation_coding_agent", "m1", "ducky", "gpt-made-up", "openai"),
        ("set_conversation_coding_agent", "m1", "Default", " other ", ""),
        ("set_conversation_coding_agent", "m1", "no-such-agent", "", ""),
        ("set_conversation_coding_agent", "nope", "ducky"),
        ("adopt_default_model", "m1"),
        ("adopt_default_model", "m2"),
        ("adopt_default_model", "m2", True),
        ("adopt_default_model", "hub"),
        ("adopt_default_model", "nope"),
        ("group_set_member_model", "m1", "m2", ""),
        ("group_set_member_model", "hub", "m2", "x"),
        ("group_set_member_model", "nope", "m2", ""),
    ]

    def run(call) -> list:
        _seed("m1", model="seed-model")
        _seed("m2")
        _seed("hub", group=True)
        return [(plain(call(*step)), _chat("m1"), _chat("m2")) for step in steps]

    theirs = run(python.call)
    assert run(rust_store.call) == theirs
    assert theirs[0][0][1]["result"]["model"] == "gpt-made-up"
