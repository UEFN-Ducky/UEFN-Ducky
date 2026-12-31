"""The settings port probe (``_port_reserved``, used by ``pick_panel_port``) reads a bind Windows
refused with WinError 10013 (English and French text) as a reserved port."""

from __future__ import annotations

import socket

import pytest

from frontend import settings

_TEXTS = {
    "en": "An attempt was made to access a socket in a way forbidden by its access permissions",
    "fr": "Une tentative d’accès à un socket de manière interdite par ses autorisations d’accès a été tentée",
}


@pytest.mark.parametrize("lang", sorted(_TEXTS))
def test_a_bind_refused_with_10013_reads_as_reserved(monkeypatch, lang) -> None:
    def refused(_sock, _address) -> None:
        exc = OSError(13, _TEXTS[lang])
        exc.winerror = 10013  # what Windows sets; built by hand so the test runs on any OS
        raise exc

    monkeypatch.setattr(socket.socket, "bind", refused)
    assert settings._port_reserved(4300) is True
