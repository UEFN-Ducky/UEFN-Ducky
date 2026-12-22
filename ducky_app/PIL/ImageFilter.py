"""Filters for ``Image.filter``."""

from __future__ import annotations

from collections.abc import Sequence
from typing import Any

from .Image import Image


class Filter:
    def filter(self, image: Image) -> Image:
        raise NotImplementedError


class MultibandFilter(Filter):
    pass


def _both(radius: Any) -> list[float]:
    return [float(v) for v in radius] if isinstance(radius, (tuple, list)) else [float(radius)] * 2


class GaussianBlur(MultibandFilter):
    name = "GaussianBlur"

    def __init__(self, radius: float | Sequence[float] = 2) -> None:
        self.radius = radius

    def filter(self, image: Image) -> Image:
        return image._run("gaussian", {"radius": _both(self.radius)})


class BoxBlur(MultibandFilter):
    name = "BoxBlur"

    def __init__(self, radius: float | Sequence[float]) -> None:
        if min(_both(radius)) < 0:
            raise ValueError("radius must be >= 0")
        self.radius = radius

    def filter(self, image: Image) -> Image:
        return image._run("box_blur", {"radius": _both(self.radius)})


class UnsharpMask(MultibandFilter):
    name = "UnsharpMask"

    def __init__(self, radius: float = 2, percent: int = 150, threshold: int = 3) -> None:
        self.radius, self.percent, self.threshold = radius, percent, threshold

    def filter(self, image: Image) -> Image:
        return image._run("unsharp", {"radius": self.radius, "percent": self.percent, "threshold": self.threshold})


class Kernel(MultibandFilter):
    name = "Kernel"

    def __init__(self, size: tuple[int, int], kernel: Sequence[float], scale: float | None = None, offset: float = 0) -> None:
        if size not in ((3, 3), (5, 5)) or len(kernel) != size[0] * size[1]:
            raise ValueError("not enough coefficients in kernel")
        self.filterargs = (size, sum(kernel) if scale is None else scale, offset, tuple(kernel))

    def filter(self, image: Image) -> Image:
        size, scale, offset, kernel = self.filterargs
        return image._run("kernel", {"side": size[0], "scale": scale, "offset": offset, "kernel": list(kernel)})


class BuiltinFilter(Kernel):
    filterargs: tuple[tuple[int, int], float, float, tuple[float, ...]]

    def __init__(self) -> None:
        """The class already holds its numbers."""


def _builtin(name: str, side: int, scale: float, offset: float, rows: str) -> Any:
    args = ((side, side), scale, offset, tuple(float(v) for v in rows.split()))
    return type(name, (BuiltinFilter,), {"name": name.title(), "filterargs": args})


BLUR = _builtin("BLUR", 5, 16, 0, "1 1 1 1 1  1 0 0 0 1  1 0 0 0 1  1 0 0 0 1  1 1 1 1 1")
CONTOUR = _builtin("CONTOUR", 3, 1, 255, "-1 -1 -1  -1 8 -1  -1 -1 -1")
DETAIL = _builtin("DETAIL", 3, 6, 0, "0 -1 0  -1 10 -1  0 -1 0")
EDGE_ENHANCE = _builtin("EDGE_ENHANCE", 3, 2, 0, "-1 -1 -1  -1 10 -1  -1 -1 -1")
EDGE_ENHANCE_MORE = _builtin("EDGE_ENHANCE_MORE", 3, 1, 0, "-1 -1 -1  -1 9 -1  -1 -1 -1")
EMBOSS = _builtin("EMBOSS", 3, 1, 128, "-1 0 0  0 1 0  0 0 0")
FIND_EDGES = _builtin("FIND_EDGES", 3, 1, 0, "-1 -1 -1  -1 8 -1  -1 -1 -1")
SHARPEN = _builtin("SHARPEN", 3, 16, 0, "-2 -2 -2  -2 32 -2  -2 -2 -2")
SMOOTH = _builtin("SMOOTH", 3, 13, 0, "1 1 1  1 5 1  1 1 1")
SMOOTH_MORE = _builtin("SMOOTH_MORE", 5, 100, 0, "1 1 1 1 1  1 5 5 5 1  1 5 44 5 1  1 5 5 5 1  1 1 1 1 1")


class RankFilter(Filter):
    name = "Rank"

    def __init__(self, size: int, rank: int) -> None:
        self.size, self.rank = size, rank

    def filter(self, image: Image) -> Image:
        return image._run("rank", {"size": self.size, "rank": self.rank})


class MedianFilter(RankFilter):
    name = "Median"

    def __init__(self, size: int = 3) -> None:
        super().__init__(size, size * size // 2)


class MinFilter(RankFilter):
    name = "Min"

    def __init__(self, size: int = 3) -> None:
        super().__init__(size, 0)


class MaxFilter(RankFilter):
    name = "Max"

    def __init__(self, size: int = 3) -> None:
        super().__init__(size, size * size - 1)
