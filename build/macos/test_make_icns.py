import io
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from make_icns import make_icns  # noqa: E402 - puts ducky_app (its PIL) on the path

from PIL import Image  # noqa: E402


def _pictures(icns: Path) -> dict[int, bytes]:
    """The PNGs in the ICNS by their size: each has a 4-letter kind, its length, its bytes."""
    data, at, found = icns.read_bytes(), 8, {}
    assert data[:4] == b"icns" and int.from_bytes(data[4:8], "big") == len(data)
    while at < len(data):
        size = int.from_bytes(data[at + 4:at + 8], "big")
        png = data[at + 8:at + size]
        found[Image.open(io.BytesIO(png)).width] = png
        at += size
    return found


def test_png_to_icns_has_32_to_1024(tmp_path):
    src = tmp_path / "icon.png"
    Image.new("RGBA", (300, 200), (255, 200, 0, 255)).save(src)
    pictures = _pictures(make_icns(src, tmp_path / "out" / "UEFN-Ducky.icns"))
    assert set(pictures) == {32, 64, 128, 256, 512, 1024}
    biggest = Image.open(io.BytesIO(pictures[1024])).convert("RGBA")
    assert biggest.getpixel((512, 20)) == (0, 0, 0, 0)  # wide source padded to a square
    assert biggest.getpixel((512, 512)) == (255, 200, 0, 255)


def test_ico_source_uses_biggest_frame(tmp_path):
    src = tmp_path / "icon.ico"
    Image.new("RGBA", (256, 256), (0, 128, 255, 255)).save(src, sizes=[(16, 16), (256, 256)])
    assert Image.open(src).size == (256, 256)
    assert max(_pictures(make_icns(src, tmp_path / "a.icns"))) == 1024
