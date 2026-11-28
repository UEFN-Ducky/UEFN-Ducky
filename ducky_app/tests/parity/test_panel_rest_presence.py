"""This PC's presence beat, the site mailbox and the account's alerts. Both backends talk
to the fake site from the same login and settings; they must send it the same calls and
give the same answers. The beat's body carries no install id."""

from __future__ import annotations

import time
from typing import Any

from .parity_harness import plain

_DEVICE = {"device_key": "device-token-1", "device_key_id": "key-mine", "email": " Ducky@Example.com "}
_PRESENCE = "/api/v1/plugins/uefn-ducky-store/collect/presence"
_DEVICE_BEAT = "/api/v1/plugins/uefn-ducky/collect/desktop-device-heartbeat"
_CHANNEL = "/api/v1/plugins/uefn-ducky/channels/desktop-rpc"
_WAIT = "/api/v1/plugins/uefn-ducky/collect/desktop-rpc-wait"
_RESULT = "/api/v1/plugins/uefn-ducky/collect/desktop-rpc-result"
_NOTIFY = "/api/v1/plugins/uefn-ducky/collect/desktop-notify"
_LEGACY = "/api/v1/plugins/uefn-ducky/collect/desktop-agent-done"


def _calls(fake) -> list[dict]:
    """The site's calls; the phone report's own time differs per run."""
    out = []
    for call in fake.calls:
        body = call.get("body")
        if isinstance(body, dict) and isinstance(body.get("remoteDirect"), dict):
            body = {**body, "remoteDirect": {k: v for k, v in body["remoteDirect"].items() if k != "at"}}
        out.append({**call, "body": body})
    return out


class _Py:
    def __init__(self, monkeypatch) -> None:
        from frontend import duckyos_account, remote_direct, usage_stats

        self.acct, self.direct = duckyos_account, remote_direct
        monkeypatch.setattr(duckyos_account, "_presence_uefn_online", lambda: False)
        monkeypatch.setattr(usage_stats, "remote_link", lambda *a, **k: None)

    def __call__(self, what: str, **body: Any) -> Any:
        acct = self.acct
        if what == "reset":
            acct._PRESENCE_LAST.update(fingerprint=None, at=0.0)
            acct._PRESENCE_LIVE_S.clear()
            with self.direct._lock:
                self.direct._last_report.clear()
            return None
        if what == "beat":
            return acct.send_presence_heartbeat(only_if_changed=bool(body.get("only_if_changed")))
        if what == "interval":
            return acct._presence_quiet_s()
        if what == "note_report":
            return self.direct.note_report(body["report"])
        if what == "alerts":
            return acct.send_account_alerts(body["items"])
        if what == "wait":
            try:
                return {"ok": True, "result": list(acct.wait_desktop_rpc(body.get("cursor")))}
            except Exception:  # noqa: BLE001 - each backend words it its own way
                return {"ok": False}
        if what == "poll_once":
            return {"ok": True, "result": acct._poll_desktop_rpc_once()}
        if what == "answer":
            acct._answer_desktop_rpc(body["pending"])
            return {"ok": True, "result": None}
        raise AssertionError(what)


class _Rs:
    def __init__(self, rust) -> None:
        self.rust = rust

    def __call__(self, what: str, **body: Any) -> Any:
        area = "mailbox" if what in ("wait", "poll_once", "answer") else "presence"
        status, reply = self.rust.request(f"/__rs/{area}/{what}", body)
        assert status == 200, (what, reply)
        if what == "wait" and not reply.get("ok"):
            return {"ok": False}
        return reply


def _both(fake, login, python_side, rust_side, story) -> None:
    from backend.store.repos import settings

    seen = []
    for side in (python_side, rust_side):
        settings.replace_all({}, {})
        login({"base_url": fake.url + "/", **_DEVICE})
        side("reset")
        fake.calls.clear()
        fake.paths.clear()
        answers = story(side)
        seen.append((plain(answers), _calls(fake)))
    (theirs, their_calls), (ours, our_calls) = seen
    assert ours == theirs
    assert our_calls == their_calls


def _set(**fields: Any) -> None:
    from frontend.settings import PanelSettings

    s = PanelSettings.load()
    for name, value in fields.items():
        setattr(s, name, value)
    s.save()


def test_the_beat_reports_once_per_change_and_learns_the_online_window(fake, login, rust_store, monkeypatch):
    from backend.agent import secrets
    from backend.store.repos.secrets import LOGIN_NAME

    def story(side) -> list:
        fake.says({"payload": {"liveSeconds": 330}}, path=_PRESENCE)
        fake.says({"payload": {"liveSeconds": 300}}, path=_DEVICE_BEAT)
        _set(remote_access=True, uefn_project_root="C:\\Islands\\Isle\\")
        side("note_report", report={"state": "connected", "connect_ms": 40, "quality": 2})
        out = [side("beat", only_if_changed=True), len(fake.calls)]
        out += [side("beat", only_if_changed=True), len(fake.calls)]  # unchanged: skipped
        out += [side("interval")]
        out += [side("beat"), len(fake.calls)]  # every beat reports
        _set(remote_access=False)  # changed: no island name, and the badge is not Live
        out += [side("beat", only_if_changed=True), len(fake.calls)]
        fake.says({"error": "down"}, status=500, path=_PRESENCE)
        out += [side("beat"), len(fake.calls)]
        secrets.clear_key(LOGIN_NAME)
        out += [side("beat"), len(fake.calls)]  # signed out: nobody is asked
        return out

    py, rs = _Py(monkeypatch), _Rs(rust_store)
    _both(fake, login, py, rs, story)
    # What the story shows, on Python's run.
    login({"base_url": fake.url + "/", **_DEVICE})
    fake.calls.clear()
    py("reset")
    out = story(py)
    assert out[:5] == [True, 2, True, 2, 90.0]
    first = fake.calls[0]["body"]
    assert first["projectLabel"] == "Isle" and first["email"] == "Ducky@Example.com" and "installId" not in first
    assert first["remoteDirect"]["state"] == "connected" and "quality" not in first["remoteDirect"]
    assert fake.calls[1]["body"] == {"keyId": "key-mine"}
    # Remote access off: no island name, and the badge's last seen is cleared.
    assert fake.calls[4]["body"]["projectLabel"] == "" and fake.calls[5]["body"] == {"keyId": "key-mine", "live": False}


def test_the_mailbox_is_read_when_told_and_answers_website_commands(fake, login, rust_store, monkeypatch):
    def results(count: int) -> list:
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and sum(c["path"] == _RESULT for c in fake.calls) < count:
            time.sleep(0.02)
        return [c["body"] for c in fake.calls if c["path"] == _RESULT]

    def story(side) -> list:
        fake.says({"cursor": 7, "messages": [{"id": 1}]}, path=_CHANNEL)
        fake.says({"cursor": 8, "messages": []}, path=_CHANNEL + "?after=7")
        out = [side("wait"), side("wait", cursor=7)]
        fake.says({"nope": 1}, status=503, path=_CHANNEL)
        out += [side("wait")]
        fake.says({"payload": {"pending": False}}, path=_WAIT)
        out += [side("poll_once")]
        fake.says({"payload": {"pending": True, "id": "m1", "method": "rtc_report", "args": {"state": "failed", "reason": "ice"}}}, path=_WAIT)
        out += [side("poll_once"), results(1)]
        for pending in (
            {"id": "m2", "method": "load_messages", "args": {"conv_id": "c1"}},  # not the website's
            {"id": "m3", "method": "pair_status", "args": {"pub": "not a key"}},
            {"id": "m4", "method": "rtc_report", "args": "not args"},
        ):
            out.append(side("answer", pending=pending))
        out.append(results(4))
        return out

    _both(fake, login, _Py(monkeypatch), _Rs(rust_store), story)
    login({"base_url": fake.url + "/", **_DEVICE})
    fake.calls.clear()
    out = story(_Py(monkeypatch))
    assert out[0] == {"ok": True, "result": [True, 7]} and out[1] == {"ok": True, "result": [False, 8]}
    assert out[2] == {"ok": False} and out[3]["result"] is False and out[4]["result"] is True
    assert out[5] == [{"id": "m1", "ok": True, "result": True}]
    assert out[-1][1] == {"id": "m2", "ok": False, "error": "method not allowed"}


def test_alerts_reach_the_account_or_an_older_sites_phone_push(fake, login, rust_store, monkeypatch):
    from backend.agent import secrets
    from backend.store.repos.secrets import LOGIN_NAME

    chat = {"title": "Done", "body": "The chat finished.", "kind": "chat", "id": "c1", "push": True}

    def story(side) -> list:
        out = [side("alerts", items=[]), side("alerts", items=["x", chat])]
        fake.says({"error": "gone"}, status=404, path=_NOTIFY)
        out += [side("alerts", items=[chat])]
        out += [side("alerts", items=[chat, {**chat, "id": "c2", "title": "T" * 100}])]
        out += [side("alerts", items=[{**chat, "push": False}])]  # nothing for the phone
        fake.says({"error": "no"}, status=400, path=_NOTIFY)
        out += [side("alerts", items=[chat])]
        secrets.clear_key(LOGIN_NAME)
        out += [side("alerts", items=[chat])]
        return out

    _both(fake, login, _Py(monkeypatch), _Rs(rust_store), story)
    legacy = [c["body"] for c in fake.calls if c["path"] == _LEGACY]
    assert legacy == [
        {"title": "Done", "body": "The chat finished.", "kind": "chat", "id": "c1"},
        {"title": "UEFN Ducky", "body": "2 updates on your PC."},
    ]


def test_the_beat_and_mailbox_start_signed_in_and_stop_at_once(fake, login, rust_store):
    from backend.agent import secrets
    from backend.store.repos.secrets import LOGIN_NAME

    rs = _Rs(rust_store)
    fake.says({"payload": {"pending": False}})
    secrets.clear_key(LOGIN_NAME)
    assert rs("start") is False  # signed out: nothing starts
    login({"base_url": fake.url + "/", **_DEVICE})
    assert rs("start") is True
    assert rust_store.request("/__rs/mailbox/waiting", {})[1]["result"] is True
    rs("stop")
    assert rs("state")["running"] is False
    assert rust_store.request("/__rs/mailbox/waiting", {})[1]["result"] is False
    rs("reset")
