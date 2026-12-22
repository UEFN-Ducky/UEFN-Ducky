"""Ready-made changes to a whole picture."""

from __future__ import annotations

from typing import Any

from .Image import Image, Resampling, Transpose, ink, new


def invert(image: Image) -> Image:
    if image.mode in ("LA", "RGBA"):
        raise OSError(f"not supported for mode {image.mode}")
    return image._run("invert")


def grayscale(image: Image) -> Image:
    return image.convert("L")


def flip(image: Image) -> Image:
    return image.transpose(Transpose.FLIP_TOP_BOTTOM)


def mirror(image: Image) -> Image:
    return image.transpose(Transpose.FLIP_LEFT_RIGHT)


def fit(image: Image, size: Any, method: int = Resampling.BICUBIC, bleed: float = 0.0, centering: Any = (0.5, 0.5)) -> Image:
    """Exactly ``size``: scaled, with what sticks out cut off."""
    rim = (bleed * image.width, bleed * image.height)
    w, h = image.width - 2 * rim[0], image.height - 2 * rim[1]
    wanted = size[0] / size[1]
    if w / h >= wanted:
        cw, ch = wanted * h, h
    else:
        cw, ch = w, w / wanted
    x, y = rim[0] + (w - cw) * centering[0], rim[1] + (h - ch) * centering[1]
    return image.resize(size, method, box=(x, y, min(x + cw, image.width), min(y + ch, image.height)))


def contain(image: Image, size: Any, method: int = Resampling.BICUBIC) -> Image:
    """As big as fits in ``size``, in the picture's own shape."""
    k = min(size[0] / image.width, size[1] / image.height)
    return image.resize((max(1, round(image.width * k)), max(1, round(image.height * k))), method)


def cover(image: Image, size: Any, method: int = Resampling.BICUBIC) -> Image:
    k = max(size[0] / image.width, size[1] / image.height)
    return image.resize((round(image.width * k), round(image.height * k)), method)


def pad(image: Image, size: Any, method: int = Resampling.BICUBIC, color: Any = None, centering: Any = (0.5, 0.5)) -> Image:
    small = contain(image, size, method)
    if small.size == tuple(size):
        return small
    out = new(image.mode, size, color)
    out.paste(small, (round((size[0] - small.width) * centering[0]), round((size[1] - small.height) * centering[1])))
    return out


def scale(image: Image, factor: float, resample: int = Resampling.BICUBIC) -> Image:
    if factor <= 0:
        raise ValueError("the factor must be greater than 0")
    return image.copy() if factor == 1 else image.resize((round(factor * image.width), round(factor * image.height)), resample)


def _sides(border: Any) -> tuple[int, int, int, int]:
    if isinstance(border, (tuple, list)):
        return (*border, *border) if len(border) == 2 else tuple(border)
    return (border,) * 4


def expand(image: Image, border: Any = 0, fill: Any = 0) -> Image:
    left, top, right, low = _sides(border)
    out = new(image.mode, (left + image.width + right, top + image.height + low), tuple(ink(fill, image.mode)))
    out.paste(image, (left, top))
    return out


def crop(image: Image, border: Any = 0) -> Image:
    left, top, right, low = _sides(border)
    return image.crop((left, top, image.width - right, image.height - low))


def posterize(image: Image, bits: int) -> Image:
    keep = ~(2 ** (8 - bits) - 1) & 255
    return image.point([i & keep for i in range(256)])


def solarize(image: Image, threshold: int = 128) -> Image:
    return image.point([i if i < threshold else 255 - i for i in range(256)])


def autocontrast(image: Image, cutoff: float = 0) -> Image:
    """Each band stretched from black to white, ``cutoff`` percent of its ends left out."""
    counts, table = image.histogram(), []
    for i in range(0, len(counts), 256):
        band = counts[i:i + 256]
        spare = sum(band) * cutoff / 100
        ends = []
        for order in (range(256), range(255, -1, -1)):
            left = spare
            for v in order:
                left -= band[v]
                if left < 0:
                    ends.append(v)
                    break
        lo, hi = ends if len(ends) == 2 else (0, 255)
        if hi > lo:
            k = 255.0 / (hi - lo)
            table += [max(0, min(255, int(v * k - lo * k))) for v in range(256)]
        else:
            table += list(range(256))
    return image.point(table)


# EXIF orientation -> what sets it upright.
_UPRIGHT = {2: Transpose.FLIP_LEFT_RIGHT, 3: Transpose.ROTATE_180, 4: Transpose.FLIP_TOP_BOTTOM, 5: Transpose.TRANSPOSE,
            6: Transpose.ROTATE_270, 7: Transpose.TRANSVERSE, 8: Transpose.ROTATE_90}


def exif_transpose(image: Image, *, in_place: bool = False) -> Image | None:
    """Turned the way the camera was held."""
    how = _UPRIGHT.get(image.getexif().get(274, 1))
    out = image.copy() if how is None else image.transpose(how)
    out.info.pop("_orientation", None)
    if not in_place:
        return out
    image._made, image._about = out._pic, {}
    image.info.pop("_orientation", None)
    return None
