"""The window's half of the peer links (``rtc.Bridge.reply`` / ``event``, ``live/rtc.rs``):
both backends take or drop the same news from made-up peers, and an answer nobody waits
for is refused alike. Nothing connects: the peers are ids and the backend is on 127.0.0.1."""

from __future__ import annotations

import base64

import pytest

BIG = base64.b64encode(b"x" * (64 * 1024 + 1)).decode()
EDGE = base64.b64encode(b"x" * (64 * 1024)).decode()

EVENTS = [
    ("peer-a", "message", {"channel": "live", "data": "aGk="}),
    ("peer-a", "message", {"channel": "live-fast", "data": ""}),
    ("peer-a", "message", {"channel": "live", "data": "aGl="}),  # stray low bits
    ("peer-a", "message", {"channel": "live", "data": "aGk"}),  # no padding
    ("peer-a", "message", {"channel": "live", "data": "aG k="}),  # not the alphabet
    ("peer-a", "message", {"channel": "other", "data": "aGk="}),
    ("peer-a", "message", {"channel": "live", "data": EDGE}),
    ("peer-a", "message", {"channel": "live", "data": BIG}),
    ("peer-a", "message", "not a dict"),
    ("peer-b", "state", {"state": "connected"}),
    ("peer-b", "state", {"state": "gone"}),
    ("peer-b", "state", {}),
    ("dev:1.a_b-c", "state", {"state": "closed"}),
    ("peer b", "state", {"state": "closed"}),
    ("", "state", {"state": "closed"}),
    ("p" * 160, "state", {"state": "new"}),
    ("p" * 161, "state", {"state": "new"}),
    ("peer-a\n", "state", {"state": "failed"}),
    ("peer-a", "nope", {"state": "failed"}),
]


def _python_delivers(peer, kind, payload):
    from backend.uefn_plugins import rtc

    got: list = []
    bridge = rtc.Bridge(push=lambda event: None)
    bridge.on_message = lambda p, channel, data: got.append({"message": [p, channel, base64.b64encode(data).decode()]})
    bridge.on_state = lambda p, state: got.append({"state": [p, state]})
    bridge.event(peer, kind, payload)
    assert len(got) <= 1
    return got[0] if got else None


@pytest.mark.parametrize("peer,kind,payload", EVENTS, ids=[str(i) for i in range(len(EVENTS))])
def test_the_same_news_reaches_the_provider(peer, kind, payload, rust) -> None:
    status, ours = rust.request("/__rs/live/rtc_event", {"peer": peer, "kind": kind, "payload": payload})
    assert status == 200 and ours == _python_delivers(peer, kind, payload)


def test_some_news_went_through() -> None:
    assert _python_delivers(*EVENTS[0]) == {"message": ["peer-a", "live", "aGk="]}
    assert _python_delivers(*EVENTS[9]) == {"state": ["peer-b", "connected"]}


def test_an_answer_nobody_waits_for_is_refused_alike(same) -> None:
    from backend.uefn_plugins import rtc

    rtc.reset_for_tests()
    try:
        assert same("rtc_reply", "r-nobody", {"offer": {"type": "offer", "sdp": "v=0"}}) == (200, {"ok": True, "result": False})
        assert same("rtc_reply", "", {}) == (200, {"ok": True, "result": False})
        assert same("rtc_event", "peer-a", "state", {"state": "connected"}) == (200, {"ok": True, "result": None})
    finally:
        rtc.reset_for_tests()
