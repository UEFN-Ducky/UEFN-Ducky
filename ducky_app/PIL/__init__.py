"""Ducky's own picture library, under the name plugins import: ``from PIL import Image``.

It is not Pillow. It answers the part of Pillow's interface that Ducky and its plugins use,
and the work is done in Rust (``native_launcher/crates/pictures``). A feature that isn't here
fails with an error naming it.

``Image.open`` gives a palette picture as RGB or RGBA and a 16-bit one as 8-bit.
"""

from __future__ import annotations

# The Pillow interface this follows, for plugins that compare versions.
__version__ = "13.0.0"


class UnidentifiedImageError(OSError):
    """The file is no picture this library reads."""
