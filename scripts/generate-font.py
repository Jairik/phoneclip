"""Bake Noto Sans Medium 2.015 with Pillow (used only to regenerate the atlas)."""

import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont


font = ImageFont.truetype(sys.argv[1], 16)
atlas = bytearray()
# Each printable ASCII glyph stores its advance and 18 rows of 4-bit coverage.
for code in range(32, 127):
    char = chr(code)
    left, top, right, bottom = font.getbbox(char, anchor="ls")
    x = max(-left, 0)
    assert right + x <= 16 and -14 <= top and bottom <= 4
    atlas.append(max(right, round(font.getlength(char))) + x)

    cell = Image.new("L", (16, 18))
    ImageDraw.Draw(cell).text((x, 14), char, font=font, fill=255, anchor="ls")
    pixels = [(value + 8) // 17 for value in cell.tobytes()]
    for high, low in zip(pixels[::2], pixels[1::2]):
        atlas.append((high << 4) | low)

out = Path(__file__).resolve().parents[1] / "src/gui/noto-sans-16.bin"
out.parent.mkdir(exist_ok=True)
out.write_bytes(atlas)
