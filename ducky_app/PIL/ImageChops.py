"""Channel arithmetic on two pictures of the same mode; the smaller size wins."""

from __future__ import annotations

from typing import Any

from .Image import Image, blend, composite, new  # noqa: F401 - ImageChops.blend and .composite are asked for


def _two(name: str) -> Any:
    def run(image1: Image, image2: Image) -> Image:
        return image1._run("chop", {"name": name}, image2)

    run.__name__ = run.__qualname__ = name
    return run


multiply, screen, lighter, darker, difference = map(_two, ("multiply", "screen", "lighter", "darker", "difference"))
add_modulo, subtract_modulo = map(_two, ("add_modulo", "subtract_modulo"))
soft_light, hard_light, overlay = map(_two, ("soft_light", "hard_light", "overlay"))
logical_and, logical_or, logical_xor = map(_two, ("logical_and", "logical_or", "logical_xor"))


def add(image1: Image, image2: Image, scale: float = 1.0, offset: float = 0) -> Image:
    return image1._run("chop", {"name": "add", "scale": scale, "offset": offset}, image2)


def subtract(image1: Image, image2: Image, scale: float = 1.0, offset: float = 0) -> Image:
    return image1._run("chop", {"name": "subtract", "scale": scale, "offset": offset}, image2)


def invert(image: Image) -> Image:
    return image._run("invert")


def offset(image: Image, xoffset: int, yoffset: int | None = None) -> Image:
    """Moved, with what leaves one side coming back in on the other."""
    return image._run("roll", {"by": [int(xoffset), int(xoffset if yoffset is None else yoffset)]})


def constant(image: Image, value: int) -> Image:
    return new("L", image.size, value)


def duplicate(image: Image) -> Image:
    return image.copy()
