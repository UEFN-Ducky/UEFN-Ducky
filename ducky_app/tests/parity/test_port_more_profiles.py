"""The Duckies editor's catalog in Rust (`port_more/profiles.rs`): the same packs, tool groups
and defaults as Python's, with the plugin host still loading on both sides."""

from __future__ import annotations

from .test_port_mcp import both, same  # noqa: F401  (the fixture and the compare)


def test_the_profile_editor_catalog(both) -> None:  # noqa: F811
    out = same(both, "get_agent_profile_editor_catalog")
    assert out["result"]["plugins_loading"] is True
    assert {"web", "tool"} <= {row["id"] for row in out["result"]["tools"]}
