from __future__ import annotations

from types import SimpleNamespace

import pytest

from backend.agent import accounts
from backend.agent.coding_agents import runner
from backend.uefn_plugins.plugin_host.testing import patch_host
from frontend.ui_web.panel_api import PanelApi


@pytest.fixture()
def reg(tmp_path, monkeypatch):
    keys: dict[str, str] = {}
    monkeypatch.setattr(accounts, "_data_root", lambda: tmp_path)
    monkeypatch.setattr(accounts._secrets, "get_key", keys.get)
    monkeypatch.setattr(accounts._secrets, "set_key", lambda k, v: keys.__setitem__(k, v))
    monkeypatch.setattr(accounts._secrets, "clear_key", lambda k: keys.pop(k, None))
    accounts._CURRENT.clear()
    accounts._RUNNING.__dict__.clear()
    accounts._STATUS.clear()
    from backend.agent.model_fetch import reset_usage_cache

    reset_usage_cache()
    primary = tmp_path / "codex-home"
    (primary / "skills").mkdir(parents=True)
    calls: list = []
    row = {
        "account_usage": lambda d: calls.append(("usage", d)) or {
            "windows": [{"id": "5h", "label": "5-hour limit", "used": 21, "limit": 100}]},
        "account_env": lambda d: {"CODEX_HOME": str(d)},
        "account_login": lambda d: {"argv": ["codex", "login"], "env": {"CODEX_HOME": str(d)}},
        "account_status": lambda d: {"loggedIn": d is not None, "email": "w@x"},
        "account_logout": lambda d: calls.append(("logout", d)),
        "account_shared": {"dirs": ["skills"], "files": [], "primary": lambda: primary},
    }
    patch_host(monkeypatch, "get_coding_agent_registration", lambda aid: row if aid == "codex" else None)
    return SimpleNamespace(keys=keys, calls=calls, primary=primary, tmp=tmp_path)


def test_env_empty_for_default_and_set_for_picked_account(reg):
    assert runner._account_env("codex") == {}
    work = accounts.add_account("codex", "Work", "login")
    accounts.set_active_account("codex", work)
    env = runner._account_env("codex")
    folder = reg.tmp / "coding_agents" / "accounts" / "codex" / work
    assert env == {"CODEX_HOME": str(folder)}
    assert accounts._is_link(folder / "skills")  # account_shared linked in
    assert accounts.current_account("codex") == work

    accounts.report_limit("codex")  # adapters: the running account is full
    assert accounts.exhausted_until("codex", work)
    assert runner._account_env("codex") == {}  # auto-switch back to default
    assert accounts.current_account("codex") == "default"


def test_env_never_raises(reg, monkeypatch):
    monkeypatch.setattr(accounts, "pick_account", lambda *_a, **_k: 1 / 0)
    assert runner._account_env("codex") == {}


def test_account_round_trip(reg):
    api = PanelApi.__new__(PanelApi)  # the RPCs touch no instance state
    work = accounts.add_account("codex", "Work", "login")
    accounts.rename_account("codex", work, "Office")
    accounts.set_active_account("codex", work)
    accounts.set_account_key("codex", work, "sk-1")
    assert reg.keys == {f"codex@{work}": "sk-1"}
    accounts.reorder_accounts("codex", [work])
    accounts.set_auto_switch("codex", False)
    listed = accounts.list_accounts("codex")
    assert [a["id"] for a in listed] == [work, "default"]
    assert listed[0]["label"] == "Office" and listed[0]["active"]
    assert accounts.auto_switch_enabled("codex") is False

    assert api.gateway_account_status("codex", work) == {"ok": True, "status": {"loggedIn": True, "email": "w@x"}}
    assert api.logout_gateway_account("codex", work)["ok"]
    assert reg.calls == [("logout", reg.tmp / "coding_agents" / "accounts" / "codex" / work)]

    login = accounts.account_login("codex", work)
    assert login["argv"] == ["codex", "login"] and login["env"]["CODEX_HOME"].endswith(work)

    accounts.remove_account("codex", "default")
    assert reg.calls[-1] == ("logout", None)  # the CLI's own login is signed out
    with pytest.raises(KeyError):
        accounts.set_active_account("codex", "nope")
    assert api.gateway_account_status("openai", "default")["ok"] is False  # no hook
    assert api.gateway_account_status("", "default")["ok"] is False
    accounts.remove_account("codex", work)
    assert reg.keys == {}


def test_usage_per_account_calls_the_right_hook(reg, monkeypatch):
    api = PanelApi.__new__(PanelApi)
    work = accounts.add_account("codex", "Work", "login")
    out = api.gateway_account_usage("codex", work)
    assert out == {"ok": True, "windows": [{"id": "5h", "label": "5-hour limit", "used": 21.0, "limit": 100.0}]}
    folder = reg.tmp / "coding_agents" / "accounts" / "codex" / work
    assert reg.calls == [("usage", folder)]
    api.gateway_account_usage("codex", work)  # cached
    api.gateway_account_usage("codex", "default")
    assert reg.calls == [("usage", folder), ("usage", None)]  # default = the CLI's own folder
    assert api.gateway_account_usage("codex", "nope")["ok"] is False

    # An API gateway: the plugin's fetch_usage gets that account's key.
    seen: list = []
    gw = {"fetch_usage": lambda key, **kw: seen.append((key, kw.get("account"))) or {
        "windows": [{"id": "rpm", "label": "Requests", "used": 1, "limit": 10}]}}
    patch_host(monkeypatch, "get_llm_provider_registration", lambda n: gw if n == "openai" else None)
    team = accounts.add_account("openai", "Team", "key")
    accounts.set_account_key("openai", team, "sk-team")
    assert api.gateway_account_usage("openai", team)["windows"][0]["label"] == "Requests"
    assert seen == [("sk-team", team)]
    gw["fetch_usage"] = lambda key, **kw: 1 / 0
    assert api.gateway_account_usage("openai", "default")["windows"] == []  # plugin error: no bars
    monkeypatch.setattr("backend.agent.model_fetch.fetch_account_usage", lambda *a, **k: 1 / 0)
    assert api.gateway_account_usage("openai", team)["ok"] is False  # never raises


def test_login_statuses_are_cached_and_never_block(reg, monkeypatch):
    ids = ["default", accounts.add_account("codex", "Work", "login")]
    asked: list = []
    real = accounts.account_status
    monkeypatch.setattr(accounts, "account_status", lambda a, i: asked.append(i) or real(a, i))
    status = accounts.login_statuses("codex", ids)
    assert status == {"default": {"loggedIn": False, "email": "w@x"}, ids[1]: {"loggedIn": True, "email": "w@x"}}
    accounts.login_statuses("codex", ids)
    assert sorted(asked) == sorted(ids)  # cached: asked once each

    import threading

    gate = threading.Event()
    accounts._STATUS.clear()
    monkeypatch.setattr(accounts, "account_status", lambda a, i: gate.wait(5) and {"loggedIn": True})
    import time

    t0 = time.monotonic()
    slow = accounts.login_statuses("codex", ids)
    assert time.monotonic() - t0 < 3 and list(slow.values()) == [None, None]
    gate.set()


def test_browser_login_hook_opens_no_terminal(reg, monkeypatch):
    """Gemini signs in hidden in the browser: no terminal tab, the table polls the status."""
    seen: list = []
    row = {
        "account_login": lambda d: {"argv": ["gemini"], "env": {}},
        "account_browser_login": lambda d: seen.append(d) or {"message": "Waiting for Google sign-in…"},
        "account_status": lambda d: {"loggedIn": False, "pending": True},
    }
    patch_host(monkeypatch, "get_coding_agent_registration", lambda aid: row if aid == "gemini_cli" else None)
    api = PanelApi.__new__(PanelApi)
    out = accounts.account_login("gemini_cli", "default")
    assert out == {"browser": True, "message": "Waiting for Google sign-in…"}
    assert seen == [None]
    assert api.gateway_account_status("gemini_cli", "default")["status"]["pending"] is True
    assert accounts._STATUS[("gemini_cli", "default")][1]["pending"] is True  # the next list sees it
    row["account_browser_login"] = lambda d: {"error": "Gemini CLI isn't installed yet."}
    with pytest.raises(ValueError, match="Gemini CLI isn't installed yet"):
        accounts.account_login("gemini_cli", "default")


def test_the_default_login_opens_the_code_box_not_a_terminal(reg, monkeypatch):
    """Claude Code / Antigravity: the table's Log in on the CLI's own sign-in opens the
    link-and-code modal; another account keeps its own folder's terminal sign-in."""
    row = {
        "login": lambda **k: {},
        "account_login": lambda d: {"argv": ["claude"], "env": {}},
        "account_status": lambda d: {"loggedIn": False},
    }
    patch_host(monkeypatch, "get_coding_agent_registration", lambda aid: row if aid == "claude_code" else None)
    assert accounts.account_login("claude_code", "default") == {"code_modal": True}
    other = accounts.add_account("claude_code", "Account 2", "login")
    assert accounts.account_login("claude_code", other)["argv"] == ["claude"]
    # One sign-in per PC (Antigravity: a code login, no per-account login): every row, and its
    # Default row is a login, not a key (the table read "Antigravity logins (0)").
    agy = {"login": lambda **k: {}, "account_status": lambda d: {"loggedIn": False}}
    patch_host(monkeypatch, "get_coding_agent_registration", lambda aid: agy if aid == "antigravity" else None)
    assert accounts.list_accounts("antigravity")[0]["kind"] == "login"
    second = accounts.add_account("antigravity", "Account 2", "login")
    assert accounts.account_login("antigravity", second) == {"code_modal": True}


def test_agent_row_says_when_its_sign_in_is_one_click(monkeypatch):
    """The setup guide's Connect reads this: a browser sign-in needs no window and no code."""
    from backend.agent.coding_agents.base import CodingAgentInfo

    rows = {
        "codex": {"login": lambda **k: {}, "account_browser_login": lambda d: {"message": "…"}},
        "claude_code": {"login": lambda **k: {}, "account_login": lambda d: {"argv": ["claude"]}},
    }
    patch_host(monkeypatch, "get_coding_agent_registration", lambda aid: rows.get(aid))
    info = lambda aid: CodingAgentInfo(id=aid, label=aid, enabled=True, available=False, status="CLI not found").to_dict()  # noqa: E731
    assert (info("codex")["one_click_login"], info("codex")["can_login"]) == (True, True)
    assert (info("claude_code")["one_click_login"], info("claude_code")["can_login"]) == (False, True)
    assert info("kimi")["one_click_login"] is False
