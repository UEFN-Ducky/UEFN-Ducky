"""Account changes reach plugin listeners the same way from the plugin sidecar (told by the
Rust backend, ``plugins::account_changed``) as from the app's own login funnel."""

from __future__ import annotations

import pytest

from backend.uefn_plugins.plugin_host import sidecar
from frontend import duckyos_account

A = {"base_url": "https://uefnducky.org", "email": "alice@example.com", "device_key": "k1"}
B = {"base_url": "https://uefnducky.org", "email": "bob@example.com", "device_key": "k2"}
# sign-in, Account → Refresh, switch, expiry (the login row goes), unpair after a new sign-in
STEPS = [({}, A), (A, A), (A, B), (B, {}), ({}, A), (A, {})]


@pytest.fixture
def heard(monkeypatch):
    from backend.uefn_plugins import scopes, spaces

    log: list[tuple] = []
    monkeypatch.setattr(duckyos_account, "_ACCOUNT_LISTENERS", [lambda before, after: log.append(("listener", before, after))])
    monkeypatch.setattr(spaces, "on_account_change", lambda before, after: log.append(("spaces", before, after)))
    monkeypatch.setattr(scopes, "forget_claims", lambda: log.append(("claims",)))
    return log


def _app_funnel(log: list) -> list:
    """What the Python backend tells plugins: ``_note_login_change``, and ``refresh_status``'s
    "ask again" (the same key twice) for a refresh."""
    for before, after in STEPS:
        if before == after:
            duckyos_account._tell_account_listeners(duckyos_account.account_key(after), duckyos_account.account_key(after))
            continue
        before_key, after_key = duckyos_account.account_key(before), duckyos_account.account_key(after)
        log.append(("claims",))
        duckyos_account._tell_account_listeners(before_key, after_key)
        from backend.uefn_plugins.scopes import account_id_for
        from backend.uefn_plugins import spaces

        spaces.on_account_change(account_id_for(before_key), account_id_for(after_key))
    return [row for row in log if row[0] != "claims"]


def test_listeners_hear_the_same_sequence(heard) -> None:
    told = sidecar.handlers(set(), set())["account_changed"]
    for before, after in STEPS:
        assert told({"before": duckyos_account.account_key(before), "after": duckyos_account.account_key(after)}) == {"told": True}
    from_sidecar = [row for row in heard if row[0] != "claims"]
    heard.clear()
    assert from_sidecar == _app_funnel(heard)
    assert ("listener", duckyos_account.account_key(A), duckyos_account.account_key(A)) in from_sidecar


def test_listeners_failing_never_stop_the_others(heard, monkeypatch) -> None:
    def broken(before, after):
        raise RuntimeError("plugin bug")

    monkeypatch.setattr(duckyos_account, "_ACCOUNT_LISTENERS", [broken, *duckyos_account._ACCOUNT_LISTENERS])
    assert sidecar.handlers(set(), set())["account_changed"]({"before": "", "after": "x|y"}) == {"told": True}
    assert ("listener", "", "x|y") in heard and ("claims",) in heard
