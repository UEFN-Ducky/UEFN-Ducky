"""Alerts (``frontend/notifications.py``, the panel's ``notify_activity``): both backends
dedupe the same alerts and send the account the same batch; Ducky-Backend alone shows them
(the first at once, the rest as one). Neither can tell here whether the person is away, so every
alert may push the phone."""

from __future__ import annotations

from typing import Any

_NOTIFY = "/api/v1/plugins/uefn-ducky/collect/desktop-notify"
_DEVICE = {"device_key": "device-token-1", "device_key_id": "key-mine", "email": "ducky@example.com"}


def _story(alert, activity, flush) -> list:
    out = [
        alert(title="Chat one", status="Needs your answer.", level="ask", kind="chat", target_id="c1", detail="Which map?"),
        alert(title="Chat one", status="Needs your answer.", level="ask", kind="chat", target_id="c1", detail="Which map?"),  # the same: once
        alert(title="Chat one", status="Finished.", level="ok", kind="chat", target_id="c1"),  # the newest row for c1 wins
        alert(title="  Build   the\nworld  " + "x" * 90, status="Failed.", level="loud", kind="workflow", target_id="w1"),
        alert(title="", status="Settings changed.", kind="settings", target_id="keys"),  # not the account's kind
        alert(title="No target", status="Done.", kind="chat"),
        activity({"phase": "done", "seconds": 5, "title": "Quick"}),  # short work: no alert
        activity({"phase": "done", "seconds": 25, "title": "Install", "detail": "3 files"}),
        activity({"phase": "error", "title": "Plugin job"}),
        activity({"phase": "done", "seconds": "30"}),
        activity({"phase": "running", "seconds": 99}),
    ]
    flush()
    return out


def _activity(job: dict) -> bool:
    """What ``notify_activity`` alerts about: a failure, or work of 20 seconds and more."""
    from frontend import notifications

    failed = job["phase"] == "error"
    if not failed and (job["phase"] != "done" or float(job["seconds"]) < notifications.LONG_WORK_S):
        return False
    return notifications.alert(job.get("title") or "UEFN Ducky", "Failed." if failed else "Finished.",
                               level="error" if failed else "ok", detail=job.get("detail") or "")


def test_alerts_dedupe_and_batch_the_same(fake, login, rust_store, monkeypatch):
    from frontend import notifications

    monkeypatch.setattr(notifications, "_idle_seconds", lambda: None)
    login({"base_url": fake.url + "/", **_DEVICE})

    def rs(what: str, **body: Any) -> Any:
        status, reply = rust_store.request(f"/__rs/notify/{what}", body)
        assert status == 200, (what, reply)
        return reply

    def sent() -> list:
        batches = [c["body"] for c in fake.calls if c["path"] == _NOTIFY]
        return [{**b, "items": [{k: v for k, v in item.items() if k != "at"} for item in b["items"]]} for b in batches]

    notifications.reset_for_tests()
    fake.calls.clear()
    ours = _story(lambda **a: notifications.alert(a.pop("title"), a.pop("status"), **a), _activity, notifications.flush_for_tests)
    our_batches = sent()
    rs("reset")
    fake.calls.clear()
    theirs = _story(lambda **a: rs("alert", **a), lambda job: rs("notify_activity", job=job), lambda: rs("flush"))
    assert theirs == ours
    assert sent() == our_batches
    toasts = [[t["title"], t["text"]] for t in rs("shown")]
    assert toasts[0] == ["Chat one", "Which map?"] and toasts[1][0] == "7 updates" and len(toasts) == 2, toasts
    assert ours == [True, False, True, True, True, True, False, True, True, True, False]
    items = our_batches[0]["items"]
    assert [i["title"] for i in items][0] == "Chat one" and items[0]["body"] == "Finished." and items[0]["push"] is True
    assert items[1]["level"] == "info" and len(items[1]["title"]) == 80
    rs("reset")
    notifications.reset_for_tests()
