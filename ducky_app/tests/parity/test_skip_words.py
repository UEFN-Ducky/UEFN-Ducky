"""Which parity skips are an unported Rust side (listed at the end) and which a missing build."""

from __future__ import annotations

from .conftest import _BACKEND_SKIP_WORDS, not_ported


def test_unported_skips_are_told_apart_from_environment_ones() -> None:
    for reason in (
        "Ducky-Backend does not serve /__rs/panel_chats yet",
        "editor_tools::tools() is not in tools::table() yet",
        "tools_window is not joined yet (tools/mod.rs set_window_prepare)",
        "signing::routes is not merged in lib.rs yet",
    ):
        assert not_ported(reason), reason
    for reason in ("git is not installed", "UEFN is open on this PC: the play nodes would act on the person's session",
                   "DPAPI is Windows-only, as the Rust tests"):
        assert not not_ported(reason), reason
    assert any(w in "Ducky-Backend is not built: run cargo build" for w in _BACKEND_SKIP_WORDS)
