"""``view_image`` on both backends: the same path rules, refusals and as-is picture.

Pictures are written into the temp project; no window opens. A picture that needs scaling
is only checked in Rust's own tests (PIL's LANCZOS bytes differ from Rust's box filter)."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from .test_tools_core import project, same  # noqa: F401 - the shared fixture


def _png(path: Path, size: tuple[int, int]) -> None:
    from PIL import Image

    Image.new("RGB", size, (90, 120, 200)).save(path, "PNG")


@pytest.mark.parametrize("args", [
    {"path": ""},
    {"path": "   "},
    {"path": "notes.md"},
    {"path": "missing.png"},
    {"path": "junk.png"},
    {"path": "../outside.png"},
    {"path": "small.png"},
    {"path": "small.png", "full_size": True},
])
def test_view_image(project: Path, rust_store: Any, args: dict[str, Any]) -> None:  # noqa: F811
    _png(project / "small.png", (40, 20))
    (project / "junk.png").write_bytes(b"not a picture")
    _, reply = rust_store.request("/__rs/tools/call/view_image", {"args": {"path": "small.png"}, "identity": {"project_root": str(project)}})
    if reply == {"error": "view_image is not a Rust tool"}:
        pytest.skip("view_image is not registered in tools::table() yet")
    same(rust_store, project, "view_image", args)
