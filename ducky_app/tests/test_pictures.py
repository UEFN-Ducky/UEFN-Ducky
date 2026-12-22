"""Ducky's own picture library (``ducky_app/PIL`` over ``native_launcher/crates/pictures``).

``SAME_AS_PILLOW`` holds what Pillow 13.0.0 answered for each operation: plugins keep old work
as lists of operations and draw it again, so these must stay the same to the byte.
"""

from __future__ import annotations

import hashlib
import io
from pathlib import Path

import pytest
from PIL import (
    Image, ImageChops, ImageColor, ImageDraw, ImageEnhance, ImageFilter, ImageFont, ImageOps, ImageStat,
    UnidentifiedImageError,
)


def picture(mode: str, seed: int = 1, size: tuple[int, int] = (61, 43)):
    n = {"L": 1, "RGB": 3, "RGBA": 4}[mode]
    w, h = size
    data = bytes((x * (3 + b) + y * (5 - b) + (x * y * seed) % 37 + b * 40) % 256 for y in range(h) for x in range(w) for b in range(n))
    return Image.frombytes(mode, size, data)


def drawn(draw, mode: str = "RGBA", drawing: str | None = None):
    im = Image.new(mode, (60, 50))
    draw(ImageDraw.Draw(im, drawing))
    return im


def pasted(im, *args, **kw):
    im.paste(*args, **kw)
    return im


OPS = {
    "grey": lambda: picture("RGBA").convert("L"),
    "resize lanczos": lambda: picture("RGBA").resize((25, 70), Image.LANCZOS),
    "resize bicubic": lambda: picture("RGB").resize((90, 20)),
    "resize box": lambda: picture("L").resize((20, 20), Image.BOX, box=(2.5, 3, 50, 40)),
    "resize nearest": lambda: picture("RGB").resize((90, 20), Image.NEAREST),
    "rotate bicubic": lambda: picture("RGBA").rotate(17, Image.BICUBIC, expand=True),
    "rotate bilinear": lambda: picture("RGB").rotate(-40, Image.BILINEAR, fillcolor=(9, 8, 7)),
    "rotate quarter": lambda: picture("RGB").rotate(90, expand=True),
    "affine": lambda: picture("RGBA").transform((50, 50), Image.AFFINE, (0.9, 0.2, -3, -0.1, 1.1, 2), Image.BICUBIC),
    "perspective": lambda: picture("RGB").transform((50, 50), Image.PERSPECTIVE, (1, .1, 0, .05, 1.1, 0, .001, .002), Image.BILINEAR),
    "gaussian": lambda: picture("RGBA").filter(ImageFilter.GaussianBlur(1)),
    "gaussian wide": lambda: picture("RGB").filter(ImageFilter.GaussianBlur(7.5)),
    "unsharp": lambda: picture("RGB").filter(ImageFilter.UnsharpMask(2, 150, 3)),
    "median": lambda: picture("RGB").filter(ImageFilter.MedianFilter(5)),
    "max": lambda: picture("L").filter(ImageFilter.MaxFilter(7)),
    "emboss": lambda: picture("RGB").filter(ImageFilter.EMBOSS),
    "smooth more": lambda: picture("L").filter(ImageFilter.SMOOTH_MORE),
    "multiply": lambda: ImageChops.multiply(picture("RGB"), picture("RGB", 2)),
    "screen": lambda: ImageChops.screen(picture("RGB"), picture("RGB", 2)),
    "subtract": lambda: ImageChops.subtract(picture("RGB"), picture("RGB", 2), 1, 128),
    "offset": lambda: ImageChops.offset(picture("RGB"), 13, -7),
    "alpha composite": lambda: Image.alpha_composite(picture("RGBA"), picture("RGBA", 3)),
    "blend": lambda: Image.blend(picture("RGB"), picture("RGB", 2), .3),
    "composite": lambda: Image.composite(picture("RGB"), picture("RGB", 2), picture("L", 3)),
    "paste mask": lambda: pasted(picture("RGBA"), picture("RGBA", 2), (-10, 5), picture("RGBA", 2)),
    "paste color": lambda: pasted(picture("RGB"), "#336699", (3, 4, 20, 30)),
    "brightness": lambda: ImageEnhance.Brightness(picture("RGB")).enhance(.4),
    "contrast": lambda: ImageEnhance.Contrast(picture("RGB")).enhance(1.4),
    "fit": lambda: ImageOps.fit(picture("RGB"), (30, 40)),
    "gradients": lambda: ImageChops.add(Image.linear_gradient("L"), Image.radial_gradient("L"), 2),
    "line": lambda: drawn(lambda d: d.line((3, 4, 50, 30), fill="red")),
    "wide line": lambda: drawn(lambda d: d.line((8, 9, 50, 30), fill="red", width=5)),
    "ellipse": lambda: drawn(lambda d: d.ellipse((5, 5, 44, 30), fill="red", outline="blue", width=3)),
    "rounded": lambda: drawn(lambda d: d.rounded_rectangle((3, 4, 50, 40), 8, fill="red", outline="blue", width=2)),
    "polygon": lambda: drawn(lambda d: d.polygon([(30, 2), (40, 45), (3, 15), (55, 17), (10, 44)], fill="red")),
    "see-through shapes": lambda: drawn(lambda d: (d.rectangle((3, 4, 30, 20), fill=(255, 0, 0, 128)), d.ellipse((10, 10, 50, 40), fill=(0, 255, 0, 60))), "RGB", "RGBA"),
}
SAME_AS_PILLOW: dict[str, str] = {
    "grey": "L 61x43 1096e44865d6",
    "resize lanczos": "RGBA 25x70 47027c34e803",
    "resize bicubic": "RGB 90x20 2c0645244d05",
    "resize box": "L 20x20 14ffeb33e1c6",
    "resize nearest": "RGB 90x20 6284084c6bc6",
    "rotate bicubic": "RGBA 71x59 af1177639f2a",
    "rotate bilinear": "RGB 61x43 9f079079d354",
    "rotate quarter": "RGB 43x61 3c24ef069994",
    "affine": "RGBA 50x50 1e434d55cd5e",
    "perspective": "RGB 50x50 aaa68d6db578",
    "gaussian": "RGBA 61x43 cc2e262a1072",
    "gaussian wide": "RGB 61x43 e1d3e3e2ff80",
    "unsharp": "RGB 61x43 faadeab75366",
    "median": "RGB 61x43 2656cfc498dd",
    "max": "L 61x43 8c0f6f70a28a",
    "emboss": "RGB 61x43 dc22db1e4fab",
    "smooth more": "L 61x43 229a33f910d9",
    "multiply": "RGB 61x43 7e2e361d5525",
    "screen": "RGB 61x43 c93c27dfe58e",
    "subtract": "RGB 61x43 c997125cd710",
    "offset": "RGB 61x43 f0d3bf0598bf",
    "alpha composite": "RGBA 61x43 3ba95b426699",
    "blend": "RGB 61x43 97c16dd26513",
    "composite": "RGB 61x43 d6c92eac4970",
    "paste mask": "RGBA 61x43 0b6fbdb2c6bf",
    "paste color": "RGB 61x43 ca3278a2a18e",
    "brightness": "RGB 61x43 199e80e41934",
    "contrast": "RGB 61x43 d249f51cc5bb",
    "fit": "RGB 30x40 cf93d2f6e3b1",
    "gradients": "L 256x256 1408bf3aa922",
    "line": "RGBA 60x50 35b15d4763ff",
    "wide line": "RGBA 60x50 bee7a206c2cd",
    "ellipse": "RGBA 60x50 8ac7120ae55c",
    "rounded": "RGBA 60x50 9f540a251311",
    "polygon": "RGBA 60x50 fd0751148fdc",
    "see-through shapes": "RGB 60x50 d9576ffa386f",
}


def fingerprint(im) -> str:
    return f"{im.mode} {im.width}x{im.height} {hashlib.sha256(im.tobytes()).hexdigest()[:12]}"


@pytest.mark.parametrize("name", OPS)
def test_an_operation_answers_what_pillow_did(name: str) -> None:
    assert fingerprint(OPS[name]()) == SAME_AS_PILLOW[name]


def test_this_is_duckys_library_not_pillow() -> None:
    import PIL

    assert Path(PIL.__file__).parent == Path(__file__).resolve().parents[1] / "PIL"


def test_the_built_app_loads_only_its_own_copy(monkeypatch, tmp_path: Path) -> None:
    import sys

    from PIL import _native

    monkeypatch.setenv("DUCKY_PICTURES_LIB", str(tmp_path / "other"))
    assert _native.lib_path() == tmp_path / "other"
    monkeypatch.setattr(sys, "_MEIPASS", str(tmp_path / "app"), raising=False)
    assert _native.lib_path() == tmp_path / "app" / _native.LIB_NAME


@pytest.mark.parametrize("kind", ["PNG", "WEBP", "BMP", "TIFF", "TGA"])
def test_a_saved_file_opens_the_same(tmp_path: Path, kind: str) -> None:
    im = picture("RGBA")
    path = tmp_path / f"p.{kind.lower()}"
    im.save(path)
    with Image.open(path) as back:
        assert (back.format, back.size) == (kind, im.size)
        assert back.convert("RGBA").tobytes() == im.tobytes()


def test_a_jpeg_is_close_and_takes_no_alpha() -> None:
    im, out = Image.new("RGB", (32, 32), (200, 100, 50)), io.BytesIO()
    im.save(out, "JPEG", quality=90)
    out.seek(0)
    assert all(abs(a - b) <= 3 for a, b in zip(Image.open(out).getpixel((5, 5)), (200, 100, 50), strict=True))
    # Half the color detail unless asked otherwise: previews have size limits.
    noise, sizes = picture("RGB", size=(256, 256)), []
    for extra in ({}, {"subsampling": 0}):
        out = io.BytesIO()
        noise.save(out, "JPEG", quality=90, **extra)
        sizes.append(out.tell())
    assert sizes[0] < sizes[1] * 0.8
    with pytest.raises(OSError, match="cannot write mode RGBA as JPEG"):
        picture("RGBA").save(io.BytesIO(), "JPEG")


def test_what_is_no_picture_says_so(tmp_path: Path) -> None:
    (tmp_path / "a.png").write_bytes(b"hello")
    with pytest.raises(UnidentifiedImageError):
        Image.open(tmp_path / "a.png")
    whole = io.BytesIO()
    picture("RGB").save(whole, "PNG")
    with pytest.raises(OSError):
        Image.open(io.BytesIO(whole.getvalue()[:-200])).load()


def test_pixels_are_read_and_written_in_place() -> None:
    im = picture("RGB")
    px = im.load()
    px[2, 3] = (1, 2, 3)
    im.putpixel((-1, -1), (4, 5, 6))
    assert im.getpixel((2, 3)) == (1, 2, 3) and im.getdata()[-1] == (4, 5, 6)
    with pytest.raises(IndexError):
        px[61, 0]
    # Another picture's alpha makes a new one: the old pixels stay readable.
    im.putalpha(7)
    assert px[2, 3] == (1, 2, 3) and im.getpixel((2, 3)) == (1, 2, 3, 7)


def test_bands_come_and_go_in_another_order() -> None:
    im = Image.frombytes("RGB", (2, 1), b"\x01\x02\x03\x00\x04\x05\x06\x00", "raw", "BGRX", 0, 1)
    assert im.getdata() == [(3, 2, 1), (6, 5, 4)]
    assert im.convert("RGBA").tobytes("raw", "BGRA") == b"\x01\x02\x03\xff\x04\x05\x06\xff"
    bottom_up = Image.frombytes("L", (1, 2), b"\x07xx\x08xx", "raw", "L", 3, -1)
    assert bottom_up.tobytes() == b"\x08\x07"
    with pytest.raises(ValueError, match="BGR;16"):
        im.tobytes("raw", "BGR;16")


def test_numpy_reads_a_picture_and_makes_one() -> None:
    np = pytest.importorskip("numpy")
    im = picture("RGB")
    array = np.asarray(im)
    assert array.shape == (43, 61, 3) and tuple(array[3, 2]) == im.getpixel((2, 3))
    assert Image.fromarray(array) == im
    assert Image.fromarray(array[:, :, 0]).mode == "L"


def test_an_animation_and_an_icon(tmp_path: Path) -> None:
    frames = [Image.new("RGB", (8, 8), c) for c in ("red", "lime", "blue")]
    frames[0].save(tmp_path / "a.gif", save_all=True, append_images=frames[1:], duration=80, loop=0)
    with Image.open(tmp_path / "a.gif") as im:
        assert im.n_frames == 3
        im.seek(2)
        assert im.convert("RGB").getpixel((1, 1)) == (0, 0, 255)
        with pytest.raises(EOFError):
            im.seek(3)
    picture("RGBA", size=(256, 256)).save(tmp_path / "a.ico", sizes=[(16, 16), (48, 48), (256, 256)])
    assert Image.open(tmp_path / "a.ico").size == (256, 256)


def test_colors_and_numbers() -> None:
    assert ImageColor.getcolor("#abc", "RGBA") == (170, 187, 204, 255)
    assert ImageColor.getrgb("rebeccapurple") == (102, 51, 153) and ImageColor.getrgb("hsl(120, 100%, 50%)") == (0, 255, 0)
    with pytest.raises(ValueError, match="unknown color"):
        ImageColor.getrgb("nope")
    stat = ImageStat.Stat(Image.new("RGB", (4, 4), (10, 20, 30)))
    assert stat.mean == [10, 20, 30] and stat.stddev == [0, 0, 0]


def test_text_sits_where_its_box_says() -> None:
    try:
        font = ImageFont.load_default(24)
    except OSError as exc:  # a machine without fonts says that, and nothing else breaks
        assert "no font" in str(exc)
        return
    im = Image.new("RGBA", (200, 90))
    draw = ImageDraw.Draw(im)
    draw.multiline_text((100, 45), "Play\nagain", fill="white", font=font, anchor="mm", align="center")
    x0, y0, x1, y1 = draw.multiline_textbbox((100, 45), "Play\nagain", font=font, anchor="mm", align="center")
    left, top, right, low = im.getbbox()
    assert x0 - 1 <= left and right <= x1 + 1 and y0 - 1 <= top and low <= y1 + 1
    assert abs((left + right) / 2 - 100) <= 3 and abs((top + low) / 2 - 45) <= 8


def test_what_is_missing_is_named() -> None:
    with pytest.raises(ValueError, match="CMYK"):
        Image.new("CMYK", (1, 1))
    with pytest.raises(NotImplementedError, match="pnginfo"):
        picture("L").save(io.BytesIO(), "PNG", pnginfo=object())
