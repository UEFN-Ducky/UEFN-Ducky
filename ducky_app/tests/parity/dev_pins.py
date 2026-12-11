"""The parity answers were recorded with requirements-dev.txt's pinned packages (pytest's
parameter ids, pydantic's error texts, tiktoken's token counts). A Python with other
versions fails dozens of parity tests in ways that don't say why: conftest stops first."""

from __future__ import annotations

from collections.abc import Callable
from importlib import metadata
from pathlib import Path

REQUIREMENTS = Path(__file__).resolve().parents[3] / "requirements-dev.txt"


def pins_differ(requirements: Path = REQUIREMENTS, version_of: Callable[[str], str] = metadata.version) -> list[str]:
    """Each ``name==version`` pin of ``requirements`` this Python doesn't have, as
    ``"name installed (wants version)"``; ``installed`` is ``missing`` when it isn't there."""
    out: list[str] = []
    for line in requirements.read_text(encoding="utf-8").splitlines():
        pin = line.split("#", 1)[0].strip()
        if "==" not in pin or pin.startswith("-"):
            continue
        name, wanted = (part.strip() for part in pin.split("==", 1))
        try:
            have = version_of(name)
        except metadata.PackageNotFoundError:
            have = "missing"
        if have != wanted:
            out.append(f"{name} {have} (wants {wanted})")
    return out


def tiktoken_problem() -> str:
    """Why tiktoken can't count (its encodings download once, then load from its cache), or ''."""
    try:
        import tiktoken

        for name in ("cl100k_base", "o200k_base"):
            tiktoken.get_encoding(name)
    except Exception as exc:  # noqa: BLE001 - any reason means Python would guess the counts
        return f"tiktoken can't load its encodings: {exc}"
    return ""
