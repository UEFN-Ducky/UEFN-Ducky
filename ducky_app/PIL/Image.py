"""Pictures: open, make, change, save."""

from __future__ import annotations

import io
import math
import os
import random
import sys
from collections.abc import Callable, Sequence
from enum import IntEnum
from itertools import chain
from pathlib import Path
from typing import Any

from . import UnidentifiedImageError, __version__  # noqa: F401 - Image.__version__ is asked for
from . import _native
from ._native import PictureError, ask, call


class DecompressionBombError(Exception):
    pass


class DecompressionBombWarning(RuntimeWarning):
    pass


# Twice this many pixels is refused before a file is unpacked. None: no limit.
MAX_IMAGE_PIXELS: int | None = int(1024 * 1024 * 1024 // 4 // 3)


class Transpose(IntEnum):
    FLIP_LEFT_RIGHT = 0
    FLIP_TOP_BOTTOM = 1
    ROTATE_90 = 2
    ROTATE_180 = 3
    ROTATE_270 = 4
    TRANSPOSE = 5
    TRANSVERSE = 6


class Transform(IntEnum):
    AFFINE = 0
    EXTENT = 1
    PERSPECTIVE = 2
    QUAD = 3
    MESH = 4


class Resampling(IntEnum):
    NEAREST = 0
    BOX = 4
    BILINEAR = 2
    HAMMING = 5
    BICUBIC = 3
    LANCZOS = 1


class Dither(IntEnum):
    NONE = 0
    ORDERED = 1
    RASTERIZE = 2
    FLOYDSTEINBERG = 3


class Palette(IntEnum):
    WEB = 0
    ADAPTIVE = 1


class Quantize(IntEnum):
    MEDIANCUT = 0
    MAXCOVERAGE = 1
    FASTOCTREE = 2
    LIBIMAGEQUANT = 3


# Image.LANCZOS, Image.AFFINE, ... beside Image.Resampling.LANCZOS.
for _names in (Transpose, Transform, Resampling, Dither, Palette, Quantize):
    for _member in _names:
        setattr(sys.modules[__name__], _member.name, _member)

_BANDS = {"1": ("1",), "L": ("L",), "LA": ("L", "A"), "RGB": ("R", "G", "B"), "RGBA": ("R", "G", "B", "A"), "HSV": ("H", "S", "V")}
MODES = list(_BANDS)

EXTENSION = {
    ".png": "PNG", ".jpg": "JPEG", ".jpeg": "JPEG", ".jpe": "JPEG", ".jfif": "JPEG", ".webp": "WEBP", ".gif": "GIF",
    ".bmp": "BMP", ".ico": "ICO", ".icns": "ICNS", ".tif": "TIFF", ".tiff": "TIFF", ".tga": "TGA",
}
MIME = {
    "PNG": "image/png", "JPEG": "image/jpeg", "WEBP": "image/webp", "GIF": "image/gif", "BMP": "image/bmp",
    "ICO": "image/x-icon", "ICNS": "image/icns", "TIFF": "image/tiff", "TGA": "image/x-tga",
}


def init() -> bool:
    """Nothing to set up; kept because callers ask for it."""
    return True


preinit = init


def registered_extensions() -> dict[str, str]:
    return dict(EXTENSION)


def getmodebands(mode: str) -> int:
    return len(_BANDS[mode])


def getmodebandnames(mode: str) -> tuple[str, ...]:
    return _BANDS[mode]


def _checked(mode: str) -> str:
    if mode not in _BANDS:
        raise ValueError(f"picture mode {mode!r} is not in Ducky's picture library ({', '.join(_BANDS)} are)")
    return mode


def ink(color: Any, mode: str) -> list[int]:
    """Any way to write a color, as one value per band."""
    n = len(_BANDS[mode])
    if color is None:
        return [0] * n
    if isinstance(color, str):
        from . import ImageColor

        color = ImageColor.getcolor(color, mode)
    if isinstance(color, (int, float)):
        value = int(color)
        if n == 1:
            return [max(0, min(255, value))]
        # One number for several bands is their bytes, lowest first (LA: grey, then solid).
        values = [(value >> (8 * i)) & 255 for i in range(n)]
        return [values[0], 255] if mode == "LA" and value <= 255 else values
    values = [max(0, min(255, int(v))) for v in color]
    if len(values) == n:
        return values
    if mode in ("RGB", "HSV") and len(values) == 4:
        return values[:3]
    if mode == "RGBA" and len(values) == 3:
        return [*values, 255]
    if n == 1 and values:
        return values[:1]
    raise TypeError(f"color must be int or tuple: {mode} takes {n} values, not {len(values)}")


def _file_error(exc: PictureError, name: Any = "") -> OSError:
    if str(exc) == "cannot identify image file":
        return UnidentifiedImageError(f"cannot identify image file {name!r}")
    return OSError(str(exc))


class PixelAccess:
    """``px[x, y]``, read and write, on the picture itself."""

    def __init__(self, pic: _native.Picture) -> None:
        self._pic = pic  # keeps the memory behind the view
        self._view, self._n = pic.view(), len(_BANDS[pic.mode])
        self._w, self._h = pic.size

    def _at(self, xy: Any) -> int:
        x, y = int(xy[0]), int(xy[1])
        x, y = x + self._w if x < 0 else x, y + self._h if y < 0 else y
        if not (0 <= x < self._w and 0 <= y < self._h):
            raise IndexError("image index out of range")
        return (y * self._w + x) * self._n

    def __getitem__(self, xy: Any) -> Any:
        i = self._at(xy)
        return self._view[i] if self._n == 1 else tuple(self._view[i:i + self._n])

    def __setitem__(self, xy: Any, color: Any) -> None:
        i = self._at(xy)
        self._view[i:i + self._n] = bytes(ink(color, self._pic.mode))


class Image:
    format: str | None = None
    format_description: str | None = None
    filename: Any = ""
    readonly = 0
    palette = None

    def __init__(self) -> None:
        self.info: dict[Any, Any] = {}
        self._made: _native.Picture | None = None
        self._file, self._ext, self._about, self._frame = b"", "", {}, 0

    # ---- making one

    def _new(self, pic: _native.Picture) -> Image:
        out = Image()
        out._made, out.info = pic, dict(self.info)
        return out

    def _run(self, op: str, args: dict[str, Any] | None = None, *others: Image) -> Image:
        return self._new(call(op, args, [self._pic, *(o._pic for o in others)]))

    def _change(self, op: str, args: dict[str, Any], *others: Image) -> None:
        call(op, args, [self._pic, *(o._pic for o in others)])

    @property
    def _pic(self) -> _native.Picture:
        if self._made is None:
            if not self._file:
                raise ValueError("Operation on closed image")
            try:
                self._made = call("read", {"ext": self._ext, "frame": self._frame}, blob=self._file)
            except PictureError as exc:
                raise _file_error(exc, self.filename) from None
            if not self._about.get("moving"):
                self._file = b""
        return self._made

    # ---- what it is

    @property
    def mode(self) -> str:
        return self._made.mode if self._made is not None or not self._about else self._about["mode"]

    @property
    def size(self) -> tuple[int, int]:
        return self._made.size if self._made is not None or not self._about else tuple(self._about["size"])

    @property
    def width(self) -> int:
        return self.size[0]

    @property
    def height(self) -> int:
        return self.size[1]

    @property
    def has_transparency_data(self) -> bool:
        return self.mode in ("LA", "RGBA")

    @property
    def __array_interface__(self) -> dict[str, Any]:
        w, h = self.size
        n = len(_BANDS[self.mode])
        kind, data = "|u1", self.tobytes()
        if self.mode == "1":
            kind, data = "|b1", bytes(1 if v else 0 for v in data)
        return {"shape": (h, w) if n == 1 else (h, w, n), "typestr": kind, "version": 3, "data": data}

    def __eq__(self, other: object) -> bool:
        return (isinstance(other, Image) and self.mode == other.mode and self.size == other.size
                and self.tobytes() == other.tobytes())

    __hash__ = object.__hash__

    def __bytes__(self) -> bytes:
        return self.tobytes()

    def __repr__(self) -> str:
        return f"<PIL.Image.Image image mode={self.mode} size={self.width}x{self.height}>"

    def _repr_png_(self) -> bytes:
        out = io.BytesIO()
        self.save(out, "PNG")
        return out.getvalue()

    def __enter__(self) -> Image:
        return self

    def __exit__(self, *_: Any) -> None:
        # Pixels already read stay usable, as in Pillow: only the file is let go.
        self._file = b""

    def close(self) -> None:
        self._file, self._made, self._about = b"", None, dict(self._about, moving=False)

    def __copy__(self) -> Image:
        return self.copy()

    def __deepcopy__(self, _memo: Any) -> Image:
        return self.copy()

    def __reduce__(self) -> Any:
        return frombytes, (self.mode, self.size, self.tobytes())

    def getbands(self) -> tuple[str, ...]:
        return _BANDS[self.mode]

    def get_format_mimetype(self) -> str | None:
        return MIME.get(self.format or "")

    def getexif(self) -> dict[int, Any]:
        turned = self.info.get("_orientation", 1)
        return {} if turned == 1 else {274: turned}

    # ---- the file behind it

    def load(self) -> PixelAccess:
        return PixelAccess(self._pic)

    def verify(self) -> None:
        self._pic  # noqa: B018 - reading every pixel is the check

    def draft(self, _mode: Any, _size: Any) -> None:
        """Pillow's hint to a JPEG reader; there is nothing to tell this one."""

    @property
    def is_animated(self) -> bool:
        return self.n_frames > 1

    @property
    def n_frames(self) -> int:
        return len(self._times()) or 1

    def _times(self) -> list[int]:
        if not self._about.get("moving"):
            return []
        if "times" not in self._about:
            self._about["times"] = ask("count", {"ext": self._ext}, blob=self._file)
        return self._about["times"]

    def seek(self, frame: int) -> None:
        if frame == self._frame:
            return
        times = self._times()
        if not 0 <= frame < len(times):
            raise EOFError("no more images in this file")
        self._made, self._frame = None, frame
        self.info["duration"] = times[frame]

    def tell(self) -> int:
        return self._frame

    def save(self, fp: Any, format: str | None = None, **params: Any) -> None:
        name = os.fspath(fp) if isinstance(fp, (str, bytes, os.PathLike)) else ""
        ext = os.path.splitext(os.fsdecode(name) if name else str(getattr(fp, "name", "") or ""))[1].lower()
        kind = (format or EXTENSION.get(ext, "")).upper()
        if not kind:
            raise ValueError(f"unknown file extension: {ext}")
        kind = {"JPG": "JPEG", "TIF": "TIFF"}.get(kind, kind)
        if params.get("pnginfo") is not None:
            raise NotImplementedError("pnginfo is not in Ducky's picture library")
        pics = [self]
        args: dict[str, Any] = {"format": kind, "optimize": bool(params.get("optimize")),
                                "full_color": params.get("subsampling") in (0, "4:4:4")}
        if isinstance(params.get("quality"), (int, float)):
            args["quality"] = int(params["quality"])
        if kind == "ICO":
            pics = self._icon_sizes(params.get("sizes"), params.get("append_images") or ())
        elif params.get("save_all"):
            pics = [self, *(params.get("append_images") or ())]
            wait = params.get("duration", self.info.get("duration", 100))
            args["durations"] = [int(w) for w in wait] if isinstance(wait, (list, tuple)) else [int(wait)] * len(pics)
            if "loop" in params:
                args["loop"] = int(params["loop"])
        try:
            data = call("write", args, [p._pic for p in pics])
        except PictureError as exc:
            if str(exc).startswith("unknown file extension or format"):
                raise KeyError(kind) from None
            raise OSError(str(exc)) from None
        if name:
            Path(os.fsdecode(name)).write_bytes(data)
        else:
            fp.write(data)
            if hasattr(fp, "flush"):
                fp.flush()

    def _icon_sizes(self, sizes: Any, others: Any) -> list[Image]:
        wanted = sizes or [(s, s) for s in (16, 24, 32, 48, 64, 128, 256)]
        have = {im.size: im for im in (self, *others)}
        out = []
        for size in sorted({(int(w), int(h)) for w, h in wanted}):
            if size[0] > 256 or size[1] > 256 or size[0] > self.width or size[1] > self.height:
                continue
            made = have.get(size)
            if made is None:
                made = self.copy()
                made.thumbnail(size, Resampling.LANCZOS)
            out.append(made)
        return out or [self]

    def show(self, *_: Any, **__: Any) -> None:
        raise NotImplementedError("Image.show is not in Ducky's picture library: save the picture instead")

    # ---- pixels

    def tobytes(self, encoder_name: str = "raw", *args: Any) -> bytes:
        """The pixels, packed; ``tobytes("raw", "BGRA")`` in another order of bands."""
        if len(args) == 1 and isinstance(args[0], tuple):
            args = args[0]
        raw, stride, way = (*args, *(self.mode, 0, 1)[len(args):])
        data = bytes(self._pic.view())
        if (encoder_name, raw, stride, way) == ("raw", self.mode, 0, 1):
            return data
        n = len(_BANDS[self.mode])
        wide, order = _RAW.get(raw, (0, ()))
        if encoder_name != "raw" or stride or way != 1 or len(order) != n:
            raise ValueError(f"tobytes{(encoder_name, *args)} is not in Ducky's picture library for {self.mode}")
        out = bytearray(self.width * self.height * wide)
        for band, start in enumerate(order):
            out[start::wide] = data[band::n]
        return bytes(out)

    def getpixel(self, xy: Any) -> Any:
        return self.load()[xy]

    def putpixel(self, xy: Any, value: Any) -> None:
        self.load()[xy] = value

    def getdata(self, band: int | None = None) -> list[Any]:
        data, n = self.tobytes(), len(_BANDS[self.mode])
        if band is not None:
            return list(data[band::n])
        return list(data) if n == 1 else list(zip(*[iter(data)] * n, strict=True))

    get_flattened_data = getdata

    def putdata(self, data: Any, scale: float = 1.0, offset: float = 0.0) -> None:
        view, n = self._pic.view(), len(_BANDS[self.mode])
        values = list(data)
        if n > 1:
            values = list(chain.from_iterable(ink(v, self.mode) if isinstance(v, int) or len(v) != n else v for v in values))
        if scale != 1.0 or offset != 0.0:
            values = [v * scale + offset for v in values]
        try:
            packed = bytes(values)
        except (TypeError, ValueError):
            packed = bytes(max(0, min(255, int(v))) for v in values)
        if len(packed) > len(view):
            raise TypeError("too many data entries")
        view[:len(packed)] = packed

    def frombytes(self, data: Any, *_: Any) -> None:
        view = self._pic.view()
        if len(data) != len(view):
            raise ValueError("not enough image data" if len(data) < len(view) else "cannot decode image data")
        view[:] = bytes(data)

    def getbbox(self, *, alpha_only: bool = True) -> tuple[int, int, int, int] | None:
        box = ask("bbox", {"alpha_only": alpha_only}, [self._pic])
        return tuple(box) if box else None

    def histogram(self, mask: Image | None = None, extrema: Any = None) -> list[int]:
        return ask("histogram", None, [self._pic, *([mask._pic] if mask is not None else [])])

    def getextrema(self) -> Any:
        counts = self.histogram()
        found = []
        for i in range(0, len(counts), 256):
            used = [v for v, n in enumerate(counts[i:i + 256]) if n]
            found.append((used[0], used[-1]) if used else (0, 0))
        return found[0] if len(found) == 1 else tuple(found)

    def entropy(self, mask: Image | None = None) -> float:
        counts = self.histogram(mask)
        total = sum(counts)
        return -sum(n / total * math.log2(n / total) for n in counts if n)

    def getcolors(self, maxcolors: int = 256) -> list[tuple[int, Any]] | None:
        found = ask("colors", {"most": maxcolors}, [self._pic])
        if found is None:
            return None
        return [(n, color[0] if len(color) == 1 else tuple(color)) for n, color in found]

    # ---- the same picture, changed

    def copy(self) -> Image:
        return self._run("copy")

    def convert(self, mode: str | None = None, matrix: Any = None, dither: Any = None, palette: Any = 0, colors: int = 256) -> Image:
        if matrix is not None:
            raise NotImplementedError("convert(matrix=...) is not in Ducky's picture library")
        if mode == "P":
            return self.quantize(colors)
        return self._run("convert", {"mode": _checked(mode or self.mode)})

    def quantize(self, colors: int = 256, *_: Any, **__: Any) -> Image:
        """At most ``colors`` colors. The picture keeps its mode; there are no palettes here."""
        return self._run("quantize", {"colors": colors})

    def split(self) -> tuple[Image, ...]:
        return (self.copy(),) if len(self.getbands()) == 1 else tuple(self.getchannel(i) for i in range(len(self.getbands())))

    def getchannel(self, channel: int | str) -> Image:
        if isinstance(channel, str):
            if channel not in self.getbands():
                raise ValueError(f'The image has no channel "{channel}"')
            channel = self.getbands().index(channel)
        return self._run("band", {"band": channel})

    def putalpha(self, alpha: Image | int) -> None:
        if self.mode not in ("LA", "RGBA"):
            self._made = call("convert", {"mode": "LA" if self.mode in ("1", "L") else "RGBA"}, [self._pic])
        if not isinstance(alpha, Image):
            alpha = new("L", self.size, alpha)
        if alpha.mode not in ("1", "L"):
            raise ValueError("illegal image mode")
        self._change("put_alpha", {}, alpha)

    def crop(self, box: Any = None) -> Image:
        if box is None:
            return self.copy()
        x0, y0, x1, y1 = (round(v) for v in box)
        if x1 < x0:
            raise ValueError("Coordinate 'right' is less than 'left'")
        if y1 < y0:
            raise ValueError("Coordinate 'lower' is less than 'upper'")
        return self._run("crop", {"box": [x0, y0, x1, y1]})

    def paste(self, im: Any, box: Any = None, mask: Image | None = None) -> None:
        if isinstance(box, Image):
            if mask is not None:
                raise ValueError("If using second argument as mask, third argument must be None")
            mask, box = box, None
        box = tuple(int(v) for v in box) if box is not None else (0, 0)
        if len(box) == 2:
            like = im if isinstance(im, Image) else mask
            if like is None:
                raise ValueError("cannot determine region size; use 4-item box")
            box += (box[0] + like.width, box[1] + like.height)
        args: dict[str, Any] = {"at": box[:2], "size": [box[2] - box[0], box[3] - box[1]], "masked": mask is not None}
        others = [mask] if mask is not None else []
        if isinstance(im, Image):
            if im.size != tuple(args["size"]):
                raise ValueError("images do not match")
            others.insert(0, im if im.mode == self.mode else im.convert(self.mode))
        else:
            args["ink"] = ink(im, self.mode)
        self._change("paste", args, *others)

    def alpha_composite(self, im: Image, dest: Sequence[int] = (0, 0), source: Sequence[int] = (0, 0)) -> None:
        if min(source) < 0:
            raise ValueError("Source must be non-negative")
        over = im.crop((*source, *im.size)) if len(source) == 2 else im.crop(source)
        box = (*dest, dest[0] + over.width, dest[1] + over.height)
        self.paste(alpha_composite(self.crop(box), over), box)

    def resize(self, size: Any, resample: int | None = None, box: Any = None, reducing_gap: float | None = None) -> Image:
        w, h = (int(v) for v in size)
        whole = (0, 0, *self.size)
        if resample is None:
            resample = Resampling.BICUBIC
        if self.mode == "1":
            resample = Resampling.NEAREST
        if (w, h) == self.size and box in (None, whole):
            return self.copy()
        return self._run("resize", {"w": w, "h": h, "filter": int(resample), "box": [float(v) for v in box or whole]})

    def reduce(self, factor: Any, box: Any = None) -> Image:
        fx, fy = factor if isinstance(factor, (tuple, list)) else (factor, factor)
        part = self.crop(box) if box else self
        return part.resize((math.ceil(part.width / fx), math.ceil(part.height / fy)), Resampling.BOX)

    def thumbnail(self, size: Any, resample: int = Resampling.BICUBIC, reducing_gap: float | None = 2.0) -> None:
        w, h = (math.floor(v) for v in size)
        if w >= self.width and h >= self.height:
            return
        aspect = self.width / self.height

        def closest(value: float, off: Callable[[int], float]) -> int:
            return max(min(math.floor(value), math.ceil(value), key=off), 1)

        if w / h >= aspect:
            w = closest(h * aspect, lambda n: abs(aspect - n / h))
        else:
            h = closest(w / aspect, lambda n: 0 if n == 0 else abs(aspect - w / n))
        if (w, h) != self.size:
            self._made = self.resize((w, h), resample)._pic
            self._about = {}

    def transpose(self, method: int) -> Image:
        return self._run("transpose", {"how": int(method)})

    def rotate(self, angle: float, resample: int = Resampling.NEAREST, expand: bool | int = False, center: Any = None,
               translate: Any = None, fillcolor: Any = None) -> Image:
        angle %= 360.0
        if not (center or translate):
            if angle == 0:
                return self.copy()
            if angle == 180:
                return self.transpose(Transpose.ROTATE_180)
            if angle in (90, 270) and (expand or self.width == self.height):
                return self.transpose(Transpose.ROTATE_90 if angle == 90 else Transpose.ROTATE_270)
        w, h = self.size
        cx, cy = center or (w / 2, h / 2)
        tx, ty = translate or (0, 0)
        turn = -math.radians(angle)
        a, b = round(math.cos(turn), 15), round(math.sin(turn), 15)
        d, e = round(-math.sin(turn), 15), round(math.cos(turn), 15)

        def through(x: float, y: float, c: float, f: float) -> tuple[float, float]:
            return a * x + b * y + c, d * x + e * y + f

        c, f = through(-cx - tx, -cy - ty, 0, 0)
        c, f = c + cx, f + cy
        if expand:
            xs, ys = zip(*(through(x, y, c, f) for x, y in ((0, 0), (w, 0), (w, h), (0, h))), strict=True)
            nw, nh = math.ceil(max(xs)) - math.floor(min(xs)), math.ceil(max(ys)) - math.floor(min(ys))
            c, f = through(-(nw - w) / 2.0, -(nh - h) / 2.0, c, f)
            w, h = nw, nh
        return self.transform((w, h), Transform.AFFINE, (a, b, c, d, e, f), resample, fillcolor=fillcolor)

    def transform(self, size: Any, method: Any, data: Any = None, resample: int = Resampling.NEAREST, fill: int = 1,
                  fillcolor: Any = None) -> Image:
        w, h = (int(v) for v in size)
        parts = data if method == Transform.MESH else [((0, 0, w, h), data)]
        boxes = []
        for box, by in parts:
            bw, bh = box[2] - box[0], box[3] - box[1]
            by = [float(v) for v in by]
            if method == Transform.AFFINE:
                kind, by = "affine", by[:6]
            elif method == Transform.EXTENT:
                x0, y0, x1, y1 = by
                kind, by = "affine", [(x1 - x0) / bw, 0.0, x0, 0.0, (y1 - y0) / bh, y0]
            elif method == Transform.PERSPECTIVE:
                kind, by = "perspective", by[:8]
            elif method in (Transform.QUAD, Transform.MESH):
                nx, ny, sx, sy, ex, ey, tx, ty = by  # top left, bottom left, bottom right, top right
                kind = "quad"
                by = [nx, (tx - nx) / bw, (sx - nx) / bh, (ex - sx - tx + nx) / (bw * bh),
                      ny, (ty - ny) / bw, (sy - ny) / bh, (ey - sy - ty + ny) / (bw * bh)]
            else:
                raise ValueError("unknown transformation method")
            boxes.append({"box": [int(v) for v in box], "map": kind, "by": by})
        return self._run("transform", {"w": w, "h": h, "boxes": boxes, "filter": int(resample), "fill": ink(fillcolor, self.mode)})

    def filter(self, filter: Any) -> Image:
        made = filter() if isinstance(filter, type) else filter
        if not hasattr(made, "filter"):
            raise TypeError("filter argument should be ImageFilter.Filter instance or class")
        return made.filter(self)

    def point(self, lut: Any, mode: str | None = None) -> Image:
        if callable(lut):
            lut = [lut(i) for i in range(256)]
        table = bytes(max(0, min(255, round(v))) for v in lut)
        out = self._new(call("point", None, [self._pic], table))
        if mode in (None, self.mode):
            return out
        if mode == "1":  # anything that isn't 0 is white
            return out.point([0] + [255] * 255).convert("1")
        return out.convert(mode)


def _open_file(out: Image, fp: Any) -> Image:
    if isinstance(fp, (str, bytes, os.PathLike)):
        out.filename = os.fspath(fp)
        data = Path(os.fsdecode(out.filename)).read_bytes()
    else:
        fp.seek(0)
        data = fp.read()
        out.filename = getattr(fp, "name", "")
    out._ext = os.path.splitext(os.fsdecode(out.filename) if isinstance(out.filename, (str, bytes)) else "")[1].lstrip(".")
    try:
        out._about = ask("describe", {"ext": out._ext}, blob=data)
    except PictureError as exc:
        raise _file_error(exc, out.filename or fp) from None
    out._file, out.format = data, out._about["format"]
    w, h = out._about["size"]
    if MAX_IMAGE_PIXELS is not None and w * h > 2 * MAX_IMAGE_PIXELS:
        raise DecompressionBombError(f"Image size ({w * h} pixels) exceeds limit of {2 * MAX_IMAGE_PIXELS} pixels")
    if out._about["orientation"] != 1:
        out.info["_orientation"] = out._about["orientation"]
    return out


def open(fp: Any, mode: str = "r", formats: Any = None) -> Image:  # noqa: A001 - Pillow's name
    """What the file is, at once; its pixels when they are first needed."""
    if mode != "r":
        raise ValueError(f"bad mode {mode!r}")
    out = _open_file(Image(), fp)
    if formats is not None and out.format not in {f.upper() for f in formats}:
        raise UnidentifiedImageError(f"cannot identify image file {out.filename or fp!r}")
    return out


def _from(pic: _native.Picture) -> Image:
    out = Image()
    out._made = pic
    return out


def new(mode: str, size: Any, color: Any = 0) -> Image:
    w, h = (int(v) for v in size)
    if w < 0 or h < 0:
        raise ValueError("Width and height must be >= 0")
    return _from(call("new", {"mode": _checked(mode), "w": w, "h": h, "ink": ink(color, mode)}))


_RAW = {"BGR": (3, (2, 1, 0)), "BGRX": (4, (2, 1, 0)), "RGBX": (4, (0, 1, 2)), "XRGB": (4, (1, 2, 3)), "XBGR": (4, (3, 2, 1)),
        "BGRA": (4, (2, 1, 0, 3)), "ARGB": (4, (1, 2, 3, 0)), "ABGR": (4, (3, 2, 1, 0))}


def frombytes(mode: str, size: Any, data: Any, decoder_name: str = "raw", *args: Any) -> Image:
    """Raw pixels: ``args`` are the raw mode, the bytes per row (0: packed) and 1 or -1 (bottom up)."""
    w, h = (int(v) for v in size)
    if decoder_name != "raw":
        raise ValueError(f"decoder {decoder_name} is not in Ducky's picture library (raw is)")
    if len(args) == 1 and isinstance(args[0], tuple):
        args = args[0]
    raw, stride, way = (*args, *(mode, 0, 1)[len(args):])
    n = len(_BANDS[_checked(mode)])
    wide, order = _RAW.get(raw, (n, None))
    if order is None and raw != mode or order is not None and len(order) != n:
        raise ValueError(f"raw mode {raw} is not in Ducky's picture library for {mode}")
    data, row = bytes(data), w * wide
    if len(data) < (stride or row) * (h - 1) + row and h:
        raise ValueError("not enough image data")
    if stride and stride != row:
        data = b"".join(data[y * stride:y * stride + row] for y in range(h))
    data = data[:row * h]
    if way == -1:
        data = b"".join(data[y * row:(y + 1) * row] for y in reversed(range(h)))
    if order is not None:
        out = bytearray(w * h * n)
        for to, start in enumerate(order):
            out[to::n] = data[start::wide]
        data = bytes(out)
    return _from(call("from_bytes", {"mode": mode, "w": w, "h": h}, blob=data))


def frombuffer(mode: str, size: Any, data: Any, decoder_name: str = "raw", *args: Any) -> Image:
    return frombytes(mode, size, data, decoder_name, *args)


def fromarray(obj: Any, mode: str | None = None) -> Image:
    about = obj.__array_interface__
    shape, kind = about["shape"], about["typestr"]
    found = {2: "L"}.get(len(shape)) or {1: "L", 2: "LA", 3: "RGB", 4: "RGBA"}.get(shape[2] if len(shape) == 3 else 0)
    if found is None or kind not in ("|u1", "|b1"):
        raise TypeError(f"Cannot handle this data type: {tuple(shape[2:]) or (1, 1)}, {kind}")
    data = obj.tobytes() if hasattr(obj, "tobytes") else bytes(about["data"])
    if kind == "|b1":
        found, data = "1", bytes(255 if v else 0 for v in data)
    return frombytes(mode or found, (shape[1], shape[0]), data)


def merge(mode: str, bands: Sequence[Image]) -> Image:
    if len(bands) != len(_BANDS[_checked(mode)]):
        raise ValueError("wrong number of bands")
    return bands[0]._new(call("merge", {"mode": mode}, [b._pic for b in bands]))


def alpha_composite(im1: Image, im2: Image) -> Image:
    return im1._run("alpha_composite", None, im2)


def blend(im1: Image, im2: Image, alpha: float) -> Image:
    return im1._run("blend", {"part": float(alpha)}, im2)


def composite(image1: Image, image2: Image, mask: Image) -> Image:
    out = image2.copy()
    out.paste(image1, None, mask)
    return out


def eval(image: Image, *args: Any) -> Image:  # noqa: A001 - Pillow's name
    return image.point(args[0])


def effect_noise(size: Any, sigma: float) -> Image:
    w, h = size
    return _from(call("noise", {"w": int(w), "h": int(h), "sigma": float(sigma), "seed": random.getrandbits(63)}))


def linear_gradient(mode: str) -> Image:
    return _from(call("linear_gradient")).convert(mode)


def radial_gradient(mode: str) -> Image:
    return _from(call("radial_gradient")).convert(mode)


def is_image_type(t: Any) -> bool:
    return isinstance(t, Image)


isImageType = is_image_type
