"""The raw ``mcp.json`` editor (``get_mcp_config`` / ``set_mcp_config``) is the window's only:
both are in Python's ``REMOTE_DENY`` and Rust refuses them over HTTP (the window's call stays
on Python), so only that refusal is compared."""

from __future__ import annotations

import pytest

from .parity_harness import plain


@pytest.mark.parametrize(("method", "args"), [
    ("get_mcp_config", ()),
    ("set_mcp_config", ('{"mcpServers": {}}',)),
], ids=["get", "set"])
def test_mcp_config_is_the_window_only_on_both_sides(rust_store, method, args) -> None:
    from frontend.duckyos_account import REMOTE_DENY

    assert method in REMOTE_DENY
    assert plain(rust_store.call(method, *args)) == [403, {"ok": False, "error": "method not allowed"}]
    status, reaches = rust_store.request("/__rs/api/methods")
    assert status == 200 and reaches[method] == "window"
