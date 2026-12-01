"""The host answers every model, key and gateway-account call Rust's ``port_models`` sends it."""

from __future__ import annotations

import re
from pathlib import Path

from backend.uefn_plugins.plugin_host import panel_methods

PORT_MODELS = Path(__file__).resolve().parents[4] / "native_launcher/crates/backend/src/port_models/mod.rs"


def test_every_forwarded_and_helper_name_is_a_host_method() -> None:
    rust = PORT_MODELS.read_text(encoding="utf-8")
    table = rust.split("pub const FORWARDED", 1)[1].split("];", 1)[0]
    names = set(re.findall(r'"(\w+)"', table)) | set(re.findall(r'host\(&api, "(\w+)"', rust))
    assert len(names) == 20
    assert sorted(names - set(panel_methods.METHODS)) == []


def test_a_mixin_push_goes_to_emit(monkeypatch) -> None:
    pushed: list[dict] = []
    monkeypatch.setattr(panel_methods, "emit", pushed.append)
    panel_methods._app()._push_panel({"type": "x"})
    assert pushed == [{"type": "x"}]


def test_removing_a_default_login_signs_its_cli_out(monkeypatch) -> None:
    from backend.agent import accounts

    out: list = []
    monkeypatch.setattr(accounts, "_agent_reg", lambda p: {"account_logout": out.append})
    assert panel_methods.call({"method": "gateway_default_logout", "args": {"provider": "cli", "kind": "login"}}) == {
        "ok": True, "logged_out": True}
    assert out == [None]
    assert panel_methods.gateway_default_logout("cli", "key") == {"ok": True, "logged_out": False}
    assert out == [None]


def test_a_login_with_no_provider_is_refused() -> None:
    assert panel_methods.gateway_account_login("", "default") == {"ok": False, "error": "provider required"}
