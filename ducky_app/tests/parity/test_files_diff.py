"""The line diff: the added and removed counts the UI shows are Python's ``difflib`` counts
from both backends. Rust answers through ``/__rs/files/diff`` (``files/mod.rs``)."""

from __future__ import annotations

import pytest


def _lines(n: int, every: int = 0, blank: int = 0) -> tuple[str, str]:
    before = "".join("\n" if blank and i % blank == 0 else f"let value_{i} := {i}\n" for i in range(n))
    after = "".join(
        f"let value_{i} := {i + 1}\n" if every and i % every == 0 else ("\n" if blank and i % blank == 0 else f"let value_{i} := {i}\n")
        for i in range(n)
    )
    return before, after


_CASES = [
    ("", ""),
    ("", "a\nb\n"),
    ("a\nb\n", ""),
    ("a\nb\nc\n", "a\nc\nb\n"),
    ("a\r\nb", "a\nb\n"),
    ("a\0b\x0cc", "a\0b\x0cd"),
    ("x y\x1cz", "x y\x1dQ"),
    _lines(2_000, every=50),
    _lines(2_000, every=7, blank=3),  # popular blank lines: difflib's autojunk
    _lines(40_000, every=100),
    ("\n".join(["same"] * 500), "\n".join(["same"] * 499 + ["other"])),
]


@pytest.mark.parametrize("index", range(len(_CASES)))
def test_lines_added_and_removed_match_difflib(rust_store, index) -> None:
    from backend.workspace.paths import line_delta

    before, after = _CASES[index]
    status, ours = rust_store.request("/__rs/files/diff", {"before": before, "after": after})
    assert status == 200
    assert tuple(ours) == line_delta(before, after)
