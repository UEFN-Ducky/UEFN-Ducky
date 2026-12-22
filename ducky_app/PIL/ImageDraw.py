"""Drawing on a picture: lines, shapes and text."""

from __future__ import annotations

from collections.abc import Sequence
from typing import Any

from . import Image as _Image
from . import ImageFont, _native
from .Image import Image


def _flat(xy: Any) -> list[float]:
    """``[x, y, x, y]`` and ``[(x, y), (x, y)]`` alike."""
    out: list[float] = []
    for item in xy:
        if isinstance(item, (tuple, list)):
            out.extend(float(v) for v in item)
        else:
            out.append(float(item))
    if len(out) % 2:
        raise ValueError("wrong number of coordinates")
    return out


class ImageDraw:
    def __init__(self, im: Image, mode: str | None = None) -> None:
        im.load()
        # RGBA on an RGB picture: shapes mix in by their alpha.
        self._blend = mode == "RGBA" and im.mode == "RGB"
        if mode not in (None, im.mode) and not self._blend:
            raise ValueError("mode mismatch")
        self._image, self.im = im, im
        self.mode = mode or im.mode
        self.ink: Any = (255,) * len(_Image._BANDS[self.mode])
        self.font: Any = None
        self.fill = False
        self.fontmode = "1" if im.mode == "1" else "L"

    def getfont(self) -> Any:
        if self.font is None:
            self.font = ImageFont.load_default()
        return self.font

    def _ink(self, color: Any) -> list[int]:
        return _Image.ink(color, self.mode)

    def _shape(self, shape: str, at: list[float], color: Any, **args: Any) -> None:
        ink = self._ink(color)
        if shape in _native.SHAPES and not args.get("round") and _native.draw(
                self._image._pic, shape, at, bytes(ink), args.get("width", -1), self._blend):
            return
        self._image._change("draw", {"shape": shape, "at": at, "ink": ink, "blend": self._blend, **args})

    def _filled(self, shape: str, at: list[float], fill: Any, outline: Any, width: int, **args: Any) -> None:
        if fill is None and outline is None:
            fill, outline = (self.ink, None) if self.fill else (None, self.ink)
        if fill is not None:
            self._shape(shape, at, fill, **args)
        if outline is not None and width != 0 and (fill is None or self._ink(outline) != self._ink(fill)):
            self._shape(shape, at, outline, width=int(width), **args)

    def _color(self, fill: Any) -> Any:
        return self.ink if fill is None else fill

    # ---- lines and shapes

    def point(self, xy: Any, fill: Any = None) -> None:
        self._shape("point", _flat(xy), self._color(fill))

    def line(self, xy: Any, fill: Any = None, width: int = 0, joint: str | None = None) -> None:
        self._shape("line", _flat(xy), self._color(fill), width=max(1, int(width)), round=joint == "curve")

    def polygon(self, xy: Any, fill: Any = None, outline: Any = None, width: int = 1) -> None:
        self._filled("polygon", _flat(xy), fill, outline, width)

    def rectangle(self, xy: Any, fill: Any = None, outline: Any = None, width: int = 1) -> None:
        self._filled("rectangle", _flat(xy), fill, outline, width)

    def rounded_rectangle(self, xy: Any, radius: float = 0, fill: Any = None, outline: Any = None, width: int = 1, *,
                          corners: Sequence[bool] | None = None) -> None:
        self._filled("rounded", _flat(xy), fill, outline, width, radius=float(radius),
                     corners=[int(bool(c)) for c in corners or (True,) * 4])

    def ellipse(self, xy: Any, fill: Any = None, outline: Any = None, width: int = 1) -> None:
        self._filled("ellipse", _flat(xy), fill, outline, width)

    def circle(self, xy: Any, radius: float, fill: Any = None, outline: Any = None, width: int = 1) -> None:
        x, y = xy
        self.ellipse((x - radius, y - radius, x + radius, y + radius), fill, outline, width)

    def arc(self, xy: Any, start: float, end: float, fill: Any = None, width: int = 1) -> None:
        self._shape("arc", _flat(xy), self._color(fill), width=max(1, int(width)), start=float(start), end=float(end))

    def chord(self, xy: Any, start: float, end: float, fill: Any = None, outline: Any = None, width: int = 1) -> None:
        self._filled("chord", _flat(xy), fill, outline, width, start=float(start), end=float(end))

    def pieslice(self, xy: Any, start: float, end: float, fill: Any = None, outline: Any = None, width: int = 1) -> None:
        self._filled("slice", _flat(xy), fill, outline, width, start=float(start), end=float(end))

    def bitmap(self, xy: Any, bitmap: Image, fill: Any = None) -> None:
        self._image.paste(tuple(self._ink(self._color(fill))), (int(xy[0]), int(xy[1])), bitmap)

    # ---- text

    def _lines(self, xy: Any, text: str, font: Any, anchor: str | None, spacing: float, align: str,
               stroke_width: float) -> list[tuple[float, float, str, str]]:
        """Each line's ``x, y, anchor, text``."""
        anchor = anchor or "la"
        if len(anchor) != 2:
            raise ValueError("anchor must be a 2 character string")
        lines = text.split("\n")
        if len(lines) == 1:
            return [(xy[0], xy[1], anchor, text)]
        if anchor[1] in "tb":
            raise ValueError("anchor not supported for multiline text")
        if align not in ("left", "center", "right"):
            raise ValueError('align must be "left", "center" or "right"')
        step = font.getbbox("A", stroke_width=stroke_width)[3] + stroke_width + spacing
        widths = [font.getlength(line) for line in lines]
        top = xy[1] - (len(lines) - 1) * step * {"m": 0.5, "d": 1.0}.get(anchor[1], 0.0)
        out = []
        for i, (line, width) in enumerate(zip(lines, widths, strict=True)):
            spare = max(widths) - width
            left = xy[0] - spare * {"m": 0.5, "r": 1.0}.get(anchor[0], 0.0)
            left += spare * {"center": 0.5, "right": 1.0}.get(align, 0.0)
            out.append((left, top + i * step, anchor, line))
        return out

    def text(self, xy: Any, text: Any, fill: Any = None, font: Any = None, anchor: str | None = None, spacing: float = 4,
             align: str = "left", direction: str | None = None, features: Any = None, language: str | None = None,
             stroke_width: float = 0, stroke_fill: Any = None, embedded_color: bool = False, *, font_size: float | None = None) -> None:
        font = font or (ImageFont.load_default(font_size) if font_size else self.getfont())
        color = self._ink(self._color(fill))
        args: dict[str, Any] = {"font": font._id, "ink": color}
        if stroke_width:
            args |= {"stroke": round(stroke_width), "stroke_ink": color if stroke_fill is None else self._ink(stroke_fill)}
        text = text.decode() if isinstance(text, bytes) else str(text)
        for x, y, where, line in self._lines(xy, text, font, anchor, spacing, align, stroke_width):
            self._image._change("text", {**args, "at": [float(x), float(y)], "anchor": where, "text": line})

    multiline_text = text

    def textlength(self, text: str, font: Any = None, *_: Any, **__: Any) -> float:
        if "\n" in text:
            raise ValueError("can't measure length of multiline text")
        return (font or self.getfont()).getlength(text)

    def textbbox(self, xy: Any, text: Any, font: Any = None, anchor: str | None = None, spacing: float = 4, align: str = "left",
                 direction: str | None = None, features: Any = None, language: str | None = None, stroke_width: float = 0,
                 embedded_color: bool = False, *, font_size: float | None = None) -> tuple[float, float, float, float]:
        font = font or (ImageFont.load_default(font_size) if font_size else self.getfont())
        text = text.decode() if isinstance(text, bytes) else str(text)
        boxes = []
        for x, y, where, line in self._lines(xy, text, font, anchor, spacing, align, stroke_width):
            x0, y0, x1, y1 = font.getbbox(line, stroke_width=stroke_width, anchor=where)
            boxes.append((x + x0, y + y0, x + x1, y + y1))
        lefts, tops, rights, lows = zip(*boxes, strict=True)
        return min(lefts), min(tops), max(rights), max(lows)

    multiline_textbbox = textbbox


def Draw(im: Image, mode: str | None = None) -> ImageDraw:
    return ImageDraw(im, mode)


def floodfill(image: Image, xy: Any, value: Any, border: Any = None, thresh: float = 0) -> None:
    """Recolor the patch around ``xy``: the colors within ``thresh`` of it, or up to ``border``."""
    args = {"at": [int(xy[0]), int(xy[1])], "ink": _Image.ink(value, image.mode), "thresh": float(thresh)}
    if border is not None:
        args["border"] = _Image.ink(border, image.mode)
    image._change("flood", args)
