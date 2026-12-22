"""A PNG opened without asking what kind of file it is."""

from __future__ import annotations

from typing import Any

from . import UnidentifiedImageError
from .Image import Image, _open_file


class PngImageFile(Image):
    def __init__(self, fp: Any) -> None:
        super().__init__()
        _open_file(self, fp)
        if self.format != "PNG":
            raise UnidentifiedImageError(f"cannot identify image file {self.filename or fp!r}")
