"""remote_trust: the PC key, approved viewers, WebCrypto-format signatures, the pairing code."""

from __future__ import annotations

import base64

import pytest
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature

from frontend import remote_trust as rt

_REAL_ANNOUNCE = rt._announce  # the fixture silences it; one test needs the real one


@pytest.fixture(autouse=True)
def vault(monkeypatch):
    from backend.agent import secrets

    store: dict[str, str] = {}
    monkeypatch.setattr(secrets, "get_key", store.get)
    monkeypatch.setattr(secrets, "get_key_fresh", store.get)
    monkeypatch.setattr(secrets, "stored_key", store.get)
    monkeypatch.setattr(secrets, "set_key", lambda k, v: store.__setitem__(k, v))
    monkeypatch.setattr(secrets, "clear_key", lambda k: store.pop(k, None))
    monkeypatch.setattr(rt, "_announce", lambda vid, row: None)
    rt._PENDING.clear()
    yield store
    rt._PENDING.clear()


def _viewer() -> tuple[ec.EllipticCurvePrivateKey, str]:
    key = ec.generate_private_key(ec.SECP256R1())
    spki = key.public_key().public_bytes(serialization.Encoding.DER, serialization.PublicFormat.SubjectPublicKeyInfo)
    return key, base64.b64encode(spki).decode("ascii")


def _raw_sig(key: ec.EllipticCurvePrivateKey, msg: bytes) -> str:
    r, s = decode_dss_signature(key.sign(msg, ec.ECDSA(hashes.SHA256())))
    return base64.b64encode(r.to_bytes(32, "big") + s.to_bytes(32, "big")).decode("ascii")


def test_pc_key_is_made_once_and_signs_in_webcrypto_format(vault) -> None:
    first = rt.pc_pub_b64()
    assert rt.pc_pub_b64() == first and "BEGIN PRIVATE KEY" in vault[rt.PC_KEY]
    sig = rt.sign(b"hello")
    assert len(base64.b64decode(sig)) == 64
    assert rt.verify_with(first, b"hello", sig)
    assert not rt.verify_with(first, b"hellO", sig)


def test_only_an_approved_unrevoked_viewer_verifies() -> None:
    key, pub = _viewer()
    sig = _raw_sig(key, b"rtc1|s|1")
    vid = rt.pub_id(pub)
    assert not rt.verify(vid, b"rtc1|s|1", sig)  # not approved yet
    assert rt.approve(pub, "Pixel 9") == vid
    assert rt.verify(vid, b"rtc1|s|1", sig)
    assert rt.approved()[vid]["label"] == "Pixel 9"
    assert rt.revoke(vid) and not rt.verify(vid, b"rtc1|s|1", sig)


def test_an_entry_that_does_not_open_now_is_never_written_over(vault, monkeypatch) -> None:
    """The keyring is locked when the person allows a new phone (secrets.stored_key raises)."""
    from backend.agent import secrets

    me = rt.pc_pub_b64()
    key, old = _viewer()
    _, new = _viewer()
    vid, new_vid = rt.approve(old, "Old phone"), rt.pub_id(new)
    rt.pin_pc("k1", old)
    assert rt.pair_request({"pub": new, "label": "New phone"})["result"]["pending"]
    before = dict(vault)

    def locked(_name):
        raise OSError("this computer's keyring didn't give out Ducky's key. Unlock the keyring, then try again.")

    with monkeypatch.context() as m:
        m.setattr(secrets, "stored_key", locked)
        m.setattr(secrets, "get_key_fresh", lambda _name: None)
        for change in (rt.pc_pub_b64, lambda: rt.approve(new, "New phone"), lambda: rt.decide(new_vid, True),
                       lambda: rt.revoke(vid), lambda: rt.pin_pc("k2", new)):
            with pytest.raises(rt.TrustError, match="Unlock the keyring, then try again"):
                change()
        assert not rt.verify(vid, b"m", _raw_sig(key, b"m"))
        assert "Unlock the keyring" in rt.serve("pair_request", {"pub": new})["error"]
    assert vault == before

    assert rt.decide(new_vid, True)  # the request still waited
    assert not rt.decide(new_vid, True)
    assert rt.pc_pub_b64() == me and list(rt.approved()) == [vid, new_vid]
    assert rt.verify(vid, b"m", _raw_sig(key, b"m"))
    rt.pin_pc("k2", new)
    assert (rt.pinned_pc("k1"), rt.pinned_pc("k2")) == (old, new)


def test_der_signatures_and_other_curves_are_refused() -> None:
    key, pub = _viewer()
    der = base64.b64encode(key.sign(b"m", ec.ECDSA(hashes.SHA256()))).decode("ascii")
    assert not rt.verify_with(pub, b"m", der)
    other = ec.generate_private_key(ec.SECP384R1()).public_key()
    p384 = base64.b64encode(other.public_bytes(serialization.Encoding.DER, serialization.PublicFormat.SubjectPublicKeyInfo))
    with pytest.raises(rt.TrustError):
        rt.load_pub(p384.decode("ascii"))
    with pytest.raises(rt.TrustError):
        rt.load_pub("not base64!")


def test_a_webcrypto_signed_offer_verifies() -> None:
    # Made by WebCrypto (node's crypto.subtle, as viewerKey.ts signs on the phone).
    pub = ("MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEx2P8gR6ynBG4u5rb/cjpCHEuO3vItnmwyheOOl+Dl4znk+8VxxFrsoFs"
           "GLYzld0QdZvxf7QATKXvFL014v91OQ==")
    sig = "SEOxhwObFkC5RS0JvDNjHqgnOOpik6pXe/zOmaet7f/nVVr8J8cxbboFqtA5X0Tag6Pkri8y2w3IpbEoOXuYfA=="
    msg = rt.offer_message("s1", 1700000000, "v=0 offer")
    assert rt.verify_with(pub, msg, sig)
    assert not rt.verify_with(pub, rt.offer_message("s1", 1700000001, "v=0 offer"), sig)


def test_a_request_waits_for_this_pcs_window_and_only_three_wait() -> None:
    _, pub = _viewer()
    out = rt.pair_request({"pub": pub, "label": "  My\nPhone  "})
    assert out["ok"] and out["result"]["pending"] and out["result"]["code"] == rt.sas(rt.pc_pub_b64(), pub)
    assert rt.pending_requests()[0]["label"] == "My Phone"
    assert rt.pair_status({"pub": pub})["result"] == {"approved": False, "pending": True}
    assert rt.decide(rt.pub_id(pub), True)
    assert rt.pair_status({"pub": pub})["result"] == {"approved": True, "pending": False}
    assert rt.pair_request({"pub": pub})["result"]["approved"] is True
    waiting = [_viewer()[1] for _ in range(rt.PENDING_MAX)]
    for pub_n in waiting:
        assert rt.pair_request({"pub": pub_n})["ok"]
    # A full list never locks a new device out: the oldest request makes room.
    newest = _viewer()[1]
    assert rt.pair_request({"pub": newest})["ok"] is True
    assert rt.pair_status({"pub": waiting[0]})["result"]["pending"] is False
    assert rt.pair_status({"pub": newest})["result"]["pending"] is True
    assert len(rt.pending_requests()) == rt.PENDING_MAX
    assert rt.pair_request({"pub": "junk"})["ok"] is False


def test_denied_request_is_not_approved_and_mailbox_routes_pairing() -> None:
    from frontend import duckyos_account as acc

    _, pub = _viewer()
    got = acc.dispatch_desktop_rpc("pair_request", {"pub": pub, "label": "Tab"})
    assert got["ok"] and got["result"]["pending"]
    assert rt.decide(rt.pub_id(pub), False)
    assert acc.dispatch_desktop_rpc("pair_status", {"pub": pub})["result"]["approved"] is False
    assert {"pair_request", "pair_status"} <= acc.WEBSITE_RPC


def test_only_this_pcs_window_approves_lists_or_removes_devices() -> None:
    from frontend.duckyos_account import remote_denied

    # The methods themselves are Ducky-Backend's (panel_rest/remote.rs).
    for method in ("remote_pair_decide", "remote_devices_list", "remote_device_remove"):
        assert remote_denied(method, on_this_pc=True), method
    _, pub = _viewer()
    rt.pair_request({"pub": pub, "label": "Tab"})
    vid = rt.pub_id(pub)
    assert rt.pending_requests()[0]["id"] == vid and rt.approved() == {}
    assert rt.decide(vid, True)
    assert not rt.decide(vid, True)  # already answered
    assert list(rt.approved()) == [vid]
    assert rt.revoke(vid)
    assert rt.approved() == {}


def test_a_pair_request_toasts_on_this_pc_only(monkeypatch) -> None:
    """Hidden in the tray (Linux SNI, Windows tray): one local toast, nothing for the site or phone."""
    from frontend import notifications
    from frontend.ui_web import panel_httpd

    toasts: list[dict] = []
    events: list[dict] = []
    monkeypatch.setattr(panel_httpd, "publish_panel_events", lambda evs: events.extend(evs))
    monkeypatch.setattr(notifications, "_app_in_front", lambda: False)
    monkeypatch.setattr(notifications, "_queue_toast", toasts.append)
    monkeypatch.setattr(notifications, "_queue_site", lambda item: pytest.fail("a pair request must not reach the site"))
    _, pub = _viewer()
    _REAL_ANNOUNCE("v1", {"label": "Pixel 9", "code": "K4M9QZ", "pub": pub})
    assert events == [{"type": "remote_pair_request", "id": "v1", "label": "Pixel 9", "code": "K4M9QZ"}]
    assert len(toasts) == 1 and "K4M9QZ" in toasts[0]["text"] and toasts[0]["kind"] == ""
    monkeypatch.setattr(notifications, "_app_in_front", lambda: True)
    assert notifications.local_alert("t", "x") is False and len(toasts) == 1  # window in front: the modal is enough


def test_sas_is_stable_six_crockford_chars_and_order_matters() -> None:
    _, a = _viewer()
    _, b = _viewer()
    code = rt.sas(a, b)
    assert code == rt.sas(a, b) and len(code) == 6
    assert set(code) <= set(rt._CROCKFORD)
    assert rt.sas(b, a) != code or a == b
