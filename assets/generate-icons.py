import subprocess
import tempfile
from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen
from PIL import Image, ImageDraw


ASSETS = Path(__file__).resolve().parent
PUBLIC = ASSETS.parent / "web" / "public"
CODEPOINT = 0x1D1B7
UNITS = 1000

# The open square notehead and the ascending stem of the mensural longa.
RECTANGLES = [
    (620, 164, 658, 837),
    (342, 164, 380, 311),
    (361, 185, 641, 217),
    (361, 258, 641, 290),
]


def mask(size):
    scale = size * 4
    drawing = Image.new("L", (scale, scale))
    pen = ImageDraw.Draw(drawing)
    for left, bottom, right, top in RECTANGLES:
        pen.rectangle(
            (
                left * scale / UNITS,
                (UNITS - top) * scale / UNITS,
                right * scale / UNITS,
                (UNITS - bottom) * scale / UNITS,
            ),
            fill=255,
        )
    return drawing.resize((size, size), Image.Resampling.LANCZOS)


def icon(size, color="white"):
    shape = mask(size)
    face = Image.new("RGBA", shape.size, color)
    face.putalpha(shape)
    return face


def legacy_mac_icon(size):
    scale = size * 4
    inset = round(scale * 0.09)
    tile = Image.new("L", (scale, scale))
    ImageDraw.Draw(tile).rounded_rectangle(
        (inset, inset, scale - inset - 1, scale - inset - 1),
        radius=round(scale * 0.18),
        fill=255,
    )
    background = Image.new("RGBA", (size, size), "white")
    background.putalpha(tile.resize((size, size), Image.Resampling.LANCZOS))
    return Image.alpha_composite(background, icon(size, "black"))


def font():
    pen = TTGlyphPen(None)
    for left, bottom, right, top in RECTANGLES:
        pen.moveTo((left, bottom - 135))
        pen.lineTo((left, top - 135))
        pen.lineTo((right, top - 135))
        pen.lineTo((right, bottom - 135))
        pen.closePath()
    builder = FontBuilder(UNITS, isTTF=True)
    builder.setupGlyphOrder([".notdef", "longa"])
    builder.setupCharacterMap({CODEPOINT: "longa"})
    builder.setupGlyf({".notdef": TTGlyphPen(None).glyph(), "longa": pen.glyph()})
    builder.setupHorizontalMetrics({".notdef": (UNITS, 0), "longa": (UNITS, 342)})
    builder.setupHorizontalHeader(ascent=800, descent=-200)
    builder.setupNameTable({"familyName": "Longa Symbol", "styleName": "Regular"})
    builder.setupOS2()
    builder.setupPost()
    builder.font.flavor = "woff2"
    builder.save(PUBLIC / "longa.woff2")


def installer_artwork():
    header = Image.new("RGB", (150, 57), "white")
    mark = icon(44, "black")
    header.paste(mark, (53, 6), mark)
    header.save(ASSETS / "installer-header.bmp")

    paper = Image.new("RGB", (1040, 600), "#ebebeb")
    arrow = ImageDraw.Draw(paper)
    arrow.line([(480, 224), (558, 224)], fill="#4c4c4c", width=4)
    arrow.line([(542, 208), (558, 224), (542, 240)], fill="#4c4c4c", width=4)
    paper.resize((520, 300), Image.Resampling.LANCZOS).save(
        ASSETS / "installer-dmg.png", optimize=True
    )


def main():
    ASSETS.mkdir(exist_ok=True)
    PUBLIC.mkdir(exist_ok=True)
    icon(64).save(PUBLIC / "longa-dark.png")
    icon(64, "black").save(PUBLIC / "longa-light.png")
    icon(40, "black").save(ASSETS / "tray-mac.png")
    icon(32).save(ASSETS / "tray-win.png")
    icon(256).save(
        ASSETS / "Longa.ico",
        sizes=[(n, n) for n in (16, 24, 32, 48, 64, 128, 256)],
    )
    composer = ASSETS / "Longa.icon" / "Assets"
    composer.mkdir(exist_ok=True)
    icon(1024, "black").save(composer / "Longa.png")
    with tempfile.TemporaryDirectory() as directory:
        iconset = Path(directory) / "Longa.iconset"
        iconset.mkdir()
        for size in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                suffix = "@2x" if scale == 2 else ""
                legacy_mac_icon(size * scale).save(iconset / f"icon_{size}x{size}{suffix}.png")
        subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", ASSETS / "Longa.icns"], check=True)
    font()
    installer_artwork()


if __name__ == "__main__":
    main()
