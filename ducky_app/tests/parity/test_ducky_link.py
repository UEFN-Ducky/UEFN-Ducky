"""UEFN Ducky to UEFN Ducky (``frontend/ducky_link.py``): each backend opens what the
other sealed, derives the same PC link key, refuses the same calls and answers another
Ducky's sealed request the same way. The site is the fake one on 127.0.0.1."""

from __future__ import annotations

import base64
from typing import Any

from .conftest import ADK

_RPC = "/api/v1/plugins/uefn-ducky/collect/desktop-rpc"
_RESULT = "/api/v1/plugins/uefn-ducky/collect/desktop-rpc-result"
_DEVICE = {"device_key": "device-token-1", "device_key_id": "key-mine", "email": "ducky@example.com"}


def _b64(raw: bytes) -> str:
    return base64.b64encode(raw).decode("ascii")


def _rs(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/ducky_link/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _signed_in(fake, login) -> str:
    from backend.uefn_plugins import data_crypto

    account = login({"base_url": fake.url + "/", **_DEVICE})
    assert data_crypto.adk(account) == ADK  # cached on disk: the Rust backend reads it too
    return account


def _peer() -> tuple[Any, str]:
    """Another PC's key pair, as remote_trust writes its public half."""
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ec

    key = ec.generate_private_key(ec.SECP256R1())
    spki = key.public_key().public_bytes(serialization.Encoding.DER, serialization.PublicFormat.SubjectPublicKeyInfo)
    return key, _b64(spki)


def test_each_backend_opens_what_the_other_sealed(rust_store):
    from frontend import ducky_link

    aad = "a_1|me|you|load_messages|r1|req"
    link = bytes(range(32))
    obj = {"conv_id": "c1", "text": "héllo ✓", "n": [1, 2.5, None]}
    for key in (b"", link):
        keys = {"adk": _b64(ADK), "aad": aad, **({"key": _b64(key)} if key else {})}
        ours = ducky_link.seal(obj, adk=ADK, key=key, aad=aad.encode())
        assert _rs(rust_store, "open", env=ours, **keys) == {"ok": True, "result": obj}
        theirs = _rs(rust_store, "seal", obj=obj, **keys)
        assert theirs["sealed"].startswith(_b64(b"UDL2" if key else b"UDL1")[:4])
        assert ducky_link.open_sealed(theirs, adk=ADK, key=key, aad=aad.encode()) == obj

    def py_open(env: Any, aad_text: str, key: bytes) -> dict:
        try:
            return {"ok": True, "result": ducky_link.open_sealed(env, adk=ADK, key=key, aad=aad_text.encode())}
        except ducky_link.LinkError as exc:
            return {"ok": False, "error": str(exc)}

    env = ducky_link.seal(obj, adk=ADK, aad=aad.encode())
    # Another request's aad, an ADK envelope where a PC key is expected, no envelope at all.
    for case, aad_text, key in ((env, "a_1|me|you|load_messages|r1|res", b""), (env, aad, link), ({"sealed": "%%"}, aad, b""), ("x", aad, b"")):
        keys = {"adk": _b64(ADK), "aad": aad_text, **({"key": _b64(key)} if key else {})}
        assert _rs(rust_store, "open", env=case, **keys) == py_open(case, aad_text, key)


def test_both_derive_the_same_key_with_another_pc(rust_store):
    from frontend import ducky_link

    _, peer = _peer()
    assert _rs(rust_store, "link_key", peer=peer) == {"ok": True, "result": _b64(ducky_link.pc_link_key(peer))}
    assert _rs(rust_store, "link_key", peer="not a key")["ok"] is False


def test_a_call_is_refused_or_answered_the_same(fake, login, rust_store):
    from frontend import ducky_link

    def both(to: str, method: str, args: dict | None = None) -> list:
        fake.calls.clear()
        ours = ducky_link.call(to, method, args or {}, timeout=1)
        our_paths = [c["path"] for c in fake.calls]
        fake.calls.clear()
        theirs = _rs(rust_store, "call", to=to, method=method, args=args or {}, timeout=1)
        assert theirs == ours, (to, method)
        assert [c["path"] for c in fake.calls] == our_paths
        return [ours, our_paths]

    out = [both("key-other", "load_messages")]  # signed out
    _signed_in(fake, login)
    out += [both("a b", "load_messages"), both("key-other", "exit_all"), both("key-mine", "load_messages")]
    fake.says({"payload": {}}, path=_RPC)
    fake.says({"payload": {"status": "gone"}}, path=_RESULT)
    out.append(both("key-other", "pair_status", {"pub": "x"}))
    fake.says({"payload": {"status": "done", "ok": False, "error": "nope"}}, path=_RESULT)
    out.append(both("key-other", "pair_status"))
    fake.says({"payload": {"status": "done", "ok": True}}, path=_RESULT)
    out.append(both("key-other", "pair_status"))
    out.append(both("key-other", "load_messages"))  # no PC pinned: asks to pair, the answer is empty
    sent = [c["body"] for c in fake.calls if c["path"] == _RPC]
    assert sent and sent[0]["method"] == "pair_request" and sent[0]["keyId"] == "key-other" and "sealed" in sent[0]["args"]
    assert out[0][0]["error"] == "Sign in to your Ducky account on this UEFN Ducky first."
    assert out[4] == [{"ok": False, "error": ducky_link.NOT_ANSWERING}, [_RPC, _RESULT]]
    assert out[5][0] == {"ok": False, "error": "nope"} and out[6][0] == {"ok": True, "result": None}


def test_a_sealed_request_from_another_pc_is_answered_the_same(fake, login, rust_store):
    from frontend import ducky_link, remote_trust

    account = _signed_in(fake, login)
    _, peer = _peer()

    def both(rid: str, method: str, args: Any, key: bytes) -> list:
        ours = ducky_link.answer(rid, "key-peer", method, args)
        theirs = _rs(rust_store, "answer", rid=rid, sender="key-peer", method=method, args=args)
        res = ducky_link._aad(account, "key-peer", "key-mine", method, rid, "res")
        if "sealed" in (ours.get("result") or {}):
            ours = {**ours, "result": ducky_link.open_sealed(ours["result"], adk=ADK, key=key, aad=res)}
            theirs = {**theirs, "result": ducky_link.open_sealed(theirs["result"], adk=ADK, key=key, aad=res)}
        assert theirs == ours, method
        return ours

    req = lambda method, rid: ducky_link._aad(account, "key-peer", "key-mine", method, rid, "req")  # noqa: E731
    pairing = ducky_link.seal({"pub": peer}, adk=ADK, aad=req("pair_status", "r1"))
    out = [both("r1", "pair_status", pairing, b"")]
    out.append(both("r2", "pair_status", pairing, b""))  # sealed for r1, not r2
    out.append(both("r3", "rtc_report", {"sealed": "x"}, b""))  # no PC key: refused
    remote_trust.approve(peer, "Peer PC")
    link = ducky_link.pc_link_key(peer)
    linked = {**ducky_link.seal({"state": "failed"}, key=link, aad=req("rtc_report", "r4")), "pub": peer}
    out.append(both("r4", "rtc_report", linked, link))
    downgraded = {**ducky_link.seal({"state": "failed"}, adk=ADK, aad=req("rtc_report", "r5")), "pub": peer}
    out.append(both("r5", "rtc_report", downgraded, link))
    assert out[0] == {"ok": True, "result": {"approved": False, "pending": False}}
    assert out[1]["error"] == "This message wasn't sealed for this request by your account."
    assert out[2]["error"] == "Approve that PC in this UEFN Ducky's window first."
    assert out[3] == {"ok": True, "result": True} and out[4]["error"] == "not a sealed message"
