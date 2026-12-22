"""A picture's numbers, one per band."""

from __future__ import annotations

import math
from functools import cached_property
from typing import Any

from .Image import Image


class Stat:
    def __init__(self, image_or_list: Image | list[int], mask: Image | None = None) -> None:
        self.h: list[int] = image_or_list.histogram(mask) if isinstance(image_or_list, Image) else list(image_or_list)
        self.bands = list(range(len(self.h) // 256))
        self._per_band = [self.h[i:i + 256] for i in range(0, len(self.h), 256)]

    def _each(self, total: Any) -> list[float]:
        return [sum(total(v) * n for v, n in enumerate(band)) for band in self._per_band]

    @cached_property
    def extrema(self) -> list[tuple[int, int]]:
        used = [[v for v, n in enumerate(band) if n] for band in self._per_band]
        return [(u[0], u[-1]) if u else (255, 0) for u in used]

    @cached_property
    def count(self) -> list[int]:
        return [sum(band) for band in self._per_band]

    @cached_property
    def sum(self) -> list[float]:
        return [float(v) for v in self._each(lambda v: v)]

    @cached_property
    def sum2(self) -> list[float]:
        return [float(v) for v in self._each(lambda v: v * v)]

    @cached_property
    def mean(self) -> list[float]:
        return [s / n if n else 0 for s, n in zip(self.sum, self.count, strict=True)]

    @cached_property
    def median(self) -> list[int]:
        out = []
        for band, n in zip(self._per_band, self.count, strict=True):
            left = n // 2
            for v, c in enumerate(band):
                left -= c
                if left < 0:
                    break
            out.append(v)
        return out

    @cached_property
    def rms(self) -> list[float]:
        return [math.sqrt(s / n) if n else 0 for s, n in zip(self.sum2, self.count, strict=True)]

    @cached_property
    def var(self) -> list[float]:
        return [(s2 - s * s / n) / n if n else 0 for s2, s, n in zip(self.sum2, self.sum, self.count, strict=True)]

    @cached_property
    def stddev(self) -> list[float]:
        return [math.sqrt(v) for v in self.var]
