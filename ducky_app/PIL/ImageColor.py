"""Colors written as text: names, #hex, rgb(), hsl() and hsv()."""

from __future__ import annotations

import colorsys
import re
from typing import Any

# The CSS color names.
_NAMES = """
aliceblue f0f8ff antiquewhite faebd7 aqua 00ffff aquamarine 7fffd4 azure f0ffff beige f5f5dc bisque ffe4c4 black 000000
blanchedalmond ffebcd blue 0000ff blueviolet 8a2be2 brown a52a2a burlywood deb887 cadetblue 5f9ea0 chartreuse 7fff00
chocolate d2691e coral ff7f50 cornflowerblue 6495ed cornsilk fff8dc crimson dc143c cyan 00ffff darkblue 00008b
darkcyan 008b8b darkgoldenrod b8860b darkgray a9a9a9 darkgrey a9a9a9 darkgreen 006400 darkkhaki bdb76b
darkmagenta 8b008b darkolivegreen 556b2f darkorange ff8c00 darkorchid 9932cc darkred 8b0000 darksalmon e9967a
darkseagreen 8fbc8f darkslateblue 483d8b darkslategray 2f4f4f darkslategrey 2f4f4f darkturquoise 00ced1
darkviolet 9400d3 deeppink ff1493 deepskyblue 00bfff dimgray 696969 dimgrey 696969 dodgerblue 1e90ff
firebrick b22222 floralwhite fffaf0 forestgreen 228b22 fuchsia ff00ff gainsboro dcdcdc ghostwhite f8f8ff gold ffd700
goldenrod daa520 gray 808080 grey 808080 green 008000 greenyellow adff2f honeydew f0fff0 hotpink ff69b4
indianred cd5c5c indigo 4b0082 ivory fffff0 khaki f0e68c lavender e6e6fa lavenderblush fff0f5 lawngreen 7cfc00
lemonchiffon fffacd lightblue add8e6 lightcoral f08080 lightcyan e0ffff lightgoldenrodyellow fafad2 lightgreen 90ee90
lightgray d3d3d3 lightgrey d3d3d3 lightpink ffb6c1 lightsalmon ffa07a lightseagreen 20b2aa lightskyblue 87cefa
lightslategray 778899 lightslategrey 778899 lightsteelblue b0c4de lightyellow ffffe0 lime 00ff00 limegreen 32cd32
linen faf0e6 magenta ff00ff maroon 800000 mediumaquamarine 66cdaa mediumblue 0000cd mediumorchid ba55d3
mediumpurple 9370db mediumseagreen 3cb371 mediumslateblue 7b68ee mediumspringgreen 00fa9a mediumturquoise 48d1cc
mediumvioletred c71585 midnightblue 191970 mintcream f5fffa mistyrose ffe4e1 moccasin ffe4b5 navajowhite ffdead
navy 000080 oldlace fdf5e6 olive 808000 olivedrab 6b8e23 orange ffa500 orangered ff4500 orchid da70d6
palegoldenrod eee8aa palegreen 98fb98 paleturquoise afeeee palevioletred db7093 papayawhip ffefd5 peachpuff ffdab9
peru cd853f pink ffc0cb plum dda0dd powderblue b0e0e6 purple 800080 rebeccapurple 663399 red ff0000 rosybrown bc8f8f
royalblue 4169e1 saddlebrown 8b4513 salmon fa8072 sandybrown f4a460 seagreen 2e8b57 seashell fff5ee sienna a0522d
silver c0c0c0 skyblue 87ceeb slateblue 6a5acd slategray 708090 slategrey 708090 snow fffafa springgreen 00ff7f
steelblue 4682b4 tan d2b48c teal 008080 thistle d8bfd8 tomato ff6347 turquoise 40e0d0 violet ee82ee wheat f5deb3
white ffffff whitesmoke f5f5f5 yellow ffff00 yellowgreen 9acd32
""".split()
colormap = {name: f"#{value}" for name, value in zip(_NAMES[::2], _NAMES[1::2], strict=True)}

_NUM = r"\s*(-?\d+(?:\.\d+)?)"


def getrgb(color: str) -> tuple[int, ...]:
    """``(r, g, b)``, or ``(r, g, b, a)`` when the text gives an alpha."""
    if len(color) > 100:
        raise ValueError("color specifier is too long")
    text = color.lower()
    text = colormap.get(text, text)
    if re.fullmatch(r"#(?:[0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})", text):
        digits = text[1:] if len(text) > 5 else "".join(c * 2 for c in text[1:])
        return tuple(int(digits[i:i + 2], 16) for i in range(0, len(digits), 2))

    def is_(pattern: str) -> Any:
        found = re.fullmatch(pattern, text)
        return [float(v) for v in found.groups()] if found else None

    if m := is_(rf"rgb\({_NUM}\s*,{_NUM}\s*,{_NUM}\s*\)") or is_(rf"rgba\({_NUM}\s*,{_NUM}\s*,{_NUM}\s*,{_NUM}\s*\)"):
        return tuple(int(v) for v in m)
    if m := is_(rf"rgb\({_NUM}%\s*,{_NUM}%\s*,{_NUM}%\s*\)"):
        return tuple(int(v * 255 / 100 + 0.5) for v in m)
    if m := is_(rf"hsl\({_NUM}\s*,{_NUM}%\s*,{_NUM}%\s*\)"):
        parts = colorsys.hls_to_rgb(m[0] / 360, m[2] / 100, m[1] / 100)
        return tuple(int(v * 255 + 0.5) for v in parts)
    if m := is_(rf"hs[bv]\({_NUM}\s*,{_NUM}%\s*,{_NUM}%\s*\)"):
        parts = colorsys.hsv_to_rgb(m[0] / 360, m[1] / 100, m[2] / 100)
        return tuple(int(v * 255 + 0.5) for v in parts)
    raise ValueError(f"unknown color specifier: {color!r}")


def getcolor(color: str, mode: str) -> Any:
    """The color as ``mode`` stores it: a number for one band, a tuple for more."""
    r, g, b, *rest = getrgb(color)
    alpha = rest[0] if rest else 255
    if mode == "HSV":
        h, s, v = colorsys.rgb_to_hsv(r / 255, g / 255, b / 255)
        return int(h * 255), int(s * 255), int(v * 255)
    if mode in ("1", "L", "LA"):
        grey = (r * 19595 + g * 38470 + b * 7471 + 0x8000) >> 16
        return (grey, alpha) if mode == "LA" else grey
    return (r, g, b, alpha) if mode == "RGBA" else (r, g, b)
