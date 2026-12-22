"""An animation's pictures, one after another."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from .Image import Image


class Iterator:
    def __init__(self, im: Image) -> None:
        self.im, self.position = im, 0

    def __getitem__(self, ix: int) -> Image:
        try:
            self.im.seek(ix)
        except EOFError as exc:
            raise IndexError from exc
        return self.im

    def __iter__(self) -> Iterator:
        return self

    def __next__(self) -> Image:
        try:
            self.im.seek(self.position)
        except EOFError:
            raise StopIteration from None
        self.position += 1
        return self.im


def all_frames(im: Any, func: Callable[[Image], Image] | None = None) -> list[Image]:
    out = [frame.copy() for one in (im if isinstance(im, list) else [im]) for frame in Iterator(one)]
    return [func(frame) for frame in out] if func else out
