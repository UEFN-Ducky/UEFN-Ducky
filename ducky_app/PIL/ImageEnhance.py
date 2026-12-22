"""Brightness, contrast, color and sharpness: 0 takes it all away, 1 changes nothing."""

from __future__ import annotations

from .Image import Image, blend, new
from .ImageFilter import SMOOTH


class _Enhance:
    image: Image
    degenerate: Image

    def _start(self, image: Image, without: Image) -> None:
        if image.mode in ("LA", "RGBA"):
            without = without.copy()
            without.putalpha(image.getchannel("A"))
        self.image, self.degenerate = image, without

    def enhance(self, factor: float) -> Image:
        return blend(self.degenerate, self.image, factor)


class Brightness(_Enhance):
    def __init__(self, image: Image) -> None:
        self._start(image, new(image.mode, image.size, 0))


class Contrast(_Enhance):
    def __init__(self, image: Image) -> None:
        counts = image.convert("L").histogram()
        mean = int(sum(v * n for v, n in enumerate(counts)) / max(1, sum(counts)) + 0.5)
        self._start(image, new("L", image.size, mean).convert(image.mode))


class Color(_Enhance):
    def __init__(self, image: Image) -> None:
        self._start(image, image.convert("L").convert(image.mode))


class Sharpness(_Enhance):
    def __init__(self, image: Image) -> None:
        self._start(image, image.filter(SMOOTH))
