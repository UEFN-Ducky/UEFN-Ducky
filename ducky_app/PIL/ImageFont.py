"""Fonts: a font file at a size. Text without one uses a font the computer already has."""

from __future__ import annotations

import os
import sys
from pathlib import Path
from typing import Any

from .Image import Image, _from
from ._native import PictureError, ask, call


class Layout:
    BASIC = 0
    RAQM = 1


def _font_dirs() -> list[Path]:
    if sys.platform == "win32":
        dirs = [Path(os.environ.get("WINDIR", "")) / "Fonts", Path(os.environ.get("LOCALAPPDATA", "")) / "Microsoft/Windows/Fonts"]
    elif sys.platform == "darwin":
        dirs = [Path("/Library/Fonts"), Path("/System/Library/Fonts"), Path.home() / "Library/Fonts"]
    else:
        dirs = [Path.home() / ".local/share/fonts", Path("/usr/local/share/fonts"), Path("/usr/share/fonts")]
    return [d for d in dirs if d.is_dir()]


def _font_file(name: str) -> bytes:
    path = Path(name)
    if path.is_file():
        return path.read_bytes()
    if path.name == name:  # a bare name ("arial.ttf"): one of the computer's own
        for folder in _font_dirs():
            for wanted in {name, name + ".ttf"}:
                found = folder / wanted if (folder / wanted).is_file() else next(folder.rglob(wanted), None)
                if found is not None:
                    return found.read_bytes()
    raise OSError("cannot open resource")


class FreeTypeFont:
    """Pillow's name for a scalable font."""

    def __init__(self, font: Any = None, size: float = 10, index: int = 0, encoding: str = "", layout_engine: Any = None) -> None:
        if size <= 0:
            raise ValueError(f"font size must be greater than 0, not {size}")
        self.path, self.size, self.index, self.encoding = font, size, index, encoding
        self.layout_engine = Layout.BASIC
        self._id = 0
        if font is None:
            self._data = b""
        elif isinstance(font, (str, bytes, os.PathLike)):
            self._data = _font_file(os.fsdecode(font))
        else:
            self._data = font.read()
        self._open()

    def _open(self) -> None:
        try:
            self._id = ask("font", {"size": float(self.size), "index": self.index}, blob=self._data)
        except PictureError as exc:
            raise OSError(str(exc)) from None

    def __del__(self) -> None:
        if getattr(self, "_id", 0) and call is not None:
            call("font_free", {"font": self._id})

    def _room(self, text: Any, anchor: str | None, stroke: float) -> dict[str, Any]:
        text = text.decode() if isinstance(text, bytes) else str(text)
        return ask("text_room", {"font": self._id, "text": text, "anchor": anchor or "la", "stroke": round(stroke)})

    def getname(self) -> tuple[str | None, str | None]:
        return (Path(os.fsdecode(self.path)).stem if isinstance(self.path, (str, bytes, os.PathLike)) else None), None

    def getmetrics(self) -> tuple[int, int]:
        up, down = ask("font_metrics", {"font": self._id})
        return up, down

    def getlength(self, text: Any, mode: str = "", *_: Any, **__: Any) -> float:
        return self._room(text, None, 0)["advance"]

    def getbbox(self, text: Any, mode: str = "", direction: str | None = None, features: Any = None, language: str | None = None,
                stroke_width: float = 0, anchor: str | None = None) -> tuple[float, float, float, float]:
        room = self._room(text, anchor, stroke_width)
        (x0, y0, x1, y1), (x, y) = room["box"], room["origin"]
        whole = [int(v) if float(v).is_integer() else v for v in (x + x0, y + y0, x + x1, y + y1)]
        return whole[0], whole[1], whole[2], whole[3]

    def getmask(self, text: Any, mode: str = "", direction: str | None = None, features: Any = None, language: str | None = None,
                stroke_width: float = 0, *_: Any, **__: Any) -> Image:
        text = text.decode() if isinstance(text, bytes) else str(text)
        return _from(call("text_mask", {"font": self._id, "text": text, "stroke": round(stroke_width)}))

    def font_variant(self, font: Any = None, size: float | None = None, index: int | None = None, encoding: str | None = None,
                     layout_engine: Any = None) -> FreeTypeFont:
        out = object.__new__(FreeTypeFont)
        out.__dict__.update(self.__dict__, _id=0, size=size or self.size, index=self.index if index is None else index)
        if font is not None:
            return FreeTypeFont(font, out.size, out.index)
        out._open()
        return out

    def _axes(self, values: list[float] | None = None) -> list[dict[str, Any]]:
        axes = ask("font_axes", {"font": self._id, **({} if values is None else {"set": values})})
        if not axes:
            raise OSError("not a variation font")
        return axes

    def get_variation_axes(self) -> list[dict[str, Any]]:
        return [{**axis, "name": axis["name"].encode()} for axis in self._axes()]

    def set_variation_by_axes(self, axes: list[float]) -> None:
        self._axes([float(v) for v in axes])


def truetype(font: Any = None, size: float = 10, index: int = 0, encoding: str = "", layout_engine: Any = None) -> FreeTypeFont:
    return FreeTypeFont(font, size, index, encoding, layout_engine)


def load_default(size: float | None = None) -> FreeTypeFont:
    return FreeTypeFont(None, size or 10)
