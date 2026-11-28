"""Remote devices (``panel_remote.py``, ``remote_trust.py``): a device asks to pair, this
PC's window allows or denies it, lists and removes the approved ones. Both backends share
one ducky.db, so the same PC key and the same approved devices; each keeps its own
waiting requests, as each process does."""

from __future__ import annotations

import base64

from .parity_harness import plain


def _viewer(curve=None) -> str:
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ec

    key = ec.generate_private_key(curve or ec.SECP256R1())
    der = key.public_key().public_bytes(serialization.Encoding.DER, serialization.PublicFormat.SubjectPublicKeyInfo)
    return base64.b64encode(der).decode("ascii")


def test_a_device_pairs_is_allowed_listed_and_removed(rust_store, python):
    from cryptography.hazmat.primitives.asymmetric import ec

    from backend.agent import secrets
    from frontend import remote_trust

    rust = rust_store
    secrets.clear_memory_cache()
    remote_trust._PENDING.clear()
    remote_trust._SEEN_SIGS.clear()

    def probe(what: str, **body):
        status, reply = rust.request(f"/__rs/remote_trust/{what}", body)
        assert status == 200, reply
        return reply

    def same(method: str, **args):
        theirs = plain(python.call(method, *args.values()))
        assert theirs[0] == 200
        assert probe(method, **args) == theirs[1], method
        return theirs[1]["result"]

    probe("reset")
    pc = remote_trust.pc_pub_b64()
    assert probe("pc_pub") == pc  # the key Python made, read from the shared row

    phone, laptop = _viewer(), _viewer()
    asks = [
        {"pub": phone, "label": "  my \t  phone  "},
        {"pub": laptop, "label": "L" * 60},
        {"pub": "AAAA"},
        {"pub": "not base64!"},
        {"pub": _viewer(ec.SECP384R1())},
        {"pub": phone, "label": "asked again"},
    ]
    for body in asks:
        assert probe("pair_request", **body) == plain(remote_trust.pair_request(body)), body
    answer = remote_trust.pair_request({"pub": phone})
    assert answer["result"]["pending"] is True and answer["result"]["pcPub"] == pc
    assert remote_trust.pair_request({"pub": "AAAA"}) == {"ok": False, "error": "not a public key"}
    assert remote_trust.pair_request({"pub": _viewer(ec.SECP384R1())}) == {"ok": False, "error": "not a P-256 key"}

    listed = same("remote_devices_list")
    assert listed["devices"] == []
    assert [(row["label"], len(row["code"])) for row in listed["pending"]] == [("my phone", 6), ("L" * 40, 6)]
    # Only this PC's own window approves or removes a device: never a call over HTTP.
    for method in ("remote_devices_list", "remote_device_remove", "remote_pair_decide"):
        assert rust.call(method) == (403, {"ok": False, "error": "method not allowed"})

    assert probe("pair_status", pub=phone) == plain(remote_trust.pair_status({"pub": phone}))
    phone_id, laptop_id = remote_trust.pub_id(phone), remote_trust.pub_id(laptop)

    assert same("remote_pair_decide", viewer_id=phone_id, allow=True) == {"ok": True}
    assert same("remote_pair_decide", viewer_id=laptop_id, allow=False) == {"ok": True}
    assert same("remote_pair_decide", viewer_id=laptop_id, allow=True) == {
        "ok": False,
        "error": "That request expired. Ask the device to connect again.",
    }
    theirs = plain(python.call("remote_devices_list"))[1]["result"]
    ours = probe("remote_devices_list")["result"]
    for listed in (theirs, ours):
        assert [{k: v for k, v in row.items() if k != "added"} for row in listed["devices"]] == [
            {"id": phone_id, "label": "my phone"}
        ]
        assert listed["pending"] == []
    assert probe("pair_request", pub=phone) == plain(remote_trust.pair_request({"pub": phone}))
    assert probe("pair_status", pub=phone)["result"] == {"approved": True, "pending": False}

    assert probe("remote_device_remove", viewer_id=phone_id)["result"] == {"ok": True}
    assert plain(python.call("remote_device_remove", phone_id))[1]["result"] == {"ok": False}
    assert same("remote_device_remove", viewer_id="nobody") == {"ok": False}
    assert same("remote_devices_list")["devices"] == []
    assert probe("pair_status", pub=phone) == plain(remote_trust.pair_status({"pub": phone}))
    assert secrets.get_key_fresh(remote_trust.VIEWERS_KEY) in (None, "")
