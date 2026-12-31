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


def _refused(lang: str) -> OSError:
    exc = OSError(13, _TEXTS[lang])
    exc.winerror = 10013  # what Windows sets; built by hand so the test runs on any OS
    return exc


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


@pytest.fixture
def refuse(monkeypatch):
    """refuse(lang, ports): every bind to one of ``ports`` raises 10013 in that language."""
    real_bind = socket.socket.bind

    def install(lang: str, ports: set[int]) -> None:
        def bind(sock, address):
            if isinstance(address, tuple) and address[1] in ports:
                raise _refused(lang)
            return real_bind(sock, address)

        monkeypatch.setattr(socket.socket, "bind", bind)

    return install


@pytest.mark.parametrize("lang", sorted(_TEXTS))
def test_bind_settings_probe_reads_10013_as_reserved(refuse, lang) -> None:
    """settings._port_reserved / pick_panel_port: both paths. Not fatal (catches it)."""
    port = _free_port()
    refuse(lang, {port})
    assert settings._port_reserved(port) is True

