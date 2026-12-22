"""What this library can do, by the names Pillow gives it."""

from __future__ import annotations

# raqm is text shaping (Arabic, Hindi, ligatures): not here.
_HAS = {"pil", "jpg", "zlib", "webp", "freetype2"}


def check(feature: str) -> bool:
    return feature in _HAS


check_module = check_codec = check_feature = check


def version(feature: str) -> str | None:
    from . import __version__

    return __version__ if feature in _HAS else None
