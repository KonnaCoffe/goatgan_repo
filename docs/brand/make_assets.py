"""Cut the brand assets out of the approved sheets: source.webp (logos and
marks), illustrations-source.webp (spot illustrations) and face-source.webp
(the head used by the Windows setup program).

Usage: python docs/brand/make_assets.py   (needs Pillow and NumPy)
Writes the README logos and banner next to this file and the console icons and
login art into crates/goatgan-server/console/brand/. Rerunning overwrites them.
"""
from pathlib import Path

import numpy as np
from PIL import Image, ImageChops, ImageDraw, ImageFilter, ImageFont

HERE = Path(__file__).resolve().parent
CONSOLE = HERE.parents[1] / "crates" / "goatgan-server" / "console" / "brand"
FONT = HERE.parents[1] / "crates" / "goatgan-server" / "console" / "fonts" / "PretendardVariable-1.3.9.woff2"
NAVY = (27, 29, 46)
SHEET_NAVY = (24, 27, 42)  # the dark half of source.webp
WHITE = (255, 255, 255)
ORANGE = (232, 110, 40)
FORMATS = ["Maven", "npm", "NuGet", "Docker / OCI", "Cargo", "Raw"]

# Regions of the 1376x768 sheets: (left, top, right, bottom).
LOGO_LIGHT = (60, 40, 960, 340)
LOGO_DARK = (60, 420, 960, 730)
MASCOT_DARK = (80, 430, 310, 712)
MARK_GOAT = (1010, 60, 1360, 330)
MARK_G = (1010, 450, 1360, 700)
SPOTS = {
    "docs": (40, 100, 446, 585),
    "not-found": (470, 100, 918, 585),
    "empty": (946, 100, 1340, 585),
}


def trim(im: Image.Image, bg, pad: int) -> Image.Image:
    diff = ImageChops.difference(im.convert("RGB"), Image.new("RGB", im.size, bg))
    box = diff.convert("L").point(lambda v: 255 if v > 24 else 0).getbbox()
    l, t, r, b = box
    return im.crop((max(l - pad, 0), max(t - pad, 0), min(r + pad, im.width), min(b + pad, im.height)))


def mark(sheet: Image.Image, region, color, size: int) -> Image.Image:
    """Ink of a one-colour mark as alpha, recoloured, centred on a square."""
    gray = sheet.crop(region).convert("L")
    if gray.getpixel((2, 2)) < 128:
        gray = gray.point(lambda v: 255 - v)
    paper = max(gray.getextrema())
    alpha = gray.point(lambda v: max(0, min(255, (paper - v) * 255 // (paper - 40))))
    alpha = alpha.point(lambda v: 0 if v < 40 else v)
    alpha = alpha.crop(alpha.getbbox())
    side = int(max(alpha.size) * 1.08)
    square = Image.new("L", (side, side), 0)
    square.paste(alpha, ((side - alpha.width) // 2, (side - alpha.height) // 2))
    out = Image.new("RGBA", (side, side), color + (0,))
    out.putalpha(square)
    return out.resize((size, size), Image.LANCZOS)


def unmatte(im: Image.Image, bg) -> Image.Image:
    """Lift art off a flat background: alpha from the distance to it, colour un-mixed."""
    px = np.asarray(im.convert("RGB"), dtype=np.float32)
    bgv = np.array(bg, dtype=np.float32)
    dist = np.abs(px - bgv).max(axis=2)
    alpha = np.clip((dist - 6) / 40, 0, 1)
    safe = np.maximum(alpha, 1e-3)[..., None]
    rgb = np.clip((px - bgv * (1 - alpha[..., None])) / safe, 0, 255)
    out = np.dstack([rgb, alpha * 255]).astype(np.uint8)
    art = Image.fromarray(out)
    return art.crop(art.getchannel("A").point(lambda v: 255 if v > 8 else 0).getbbox())


def face(sheet: Image.Image, size: int) -> Image.Image:
    """The head sticker lifted off its flat ground, centred on a square."""
    flat = sheet.convert("RGB")
    ImageDraw.floodfill(flat, (0, 0), (255, 0, 255), thresh=40)
    ground = ImageChops.difference(flat, Image.new("RGB", flat.size, (255, 0, 255)))
    solid = ground.convert("L").point(lambda v: 255 if v else 0)
    # Keep the piece in the middle; anything else on the sheet is left out.
    ImageDraw.floodfill(solid, (solid.width // 2, solid.height // 2), 128)
    head = sheet.convert("RGBA")
    head.putalpha(solid.point(lambda v: 255 if v == 128 else 0))
    head = head.crop(head.getbbox())
    side = max(head.size)
    square = Image.new("RGBA", (side, side), (0, 0, 0, 0))
    square.paste(head, ((side - head.width) // 2, (side - head.height) // 2))
    return square.resize((size, size), Image.LANCZOS)


def font(size: int, weight: int) -> ImageFont.FreeTypeFont:
    f = ImageFont.truetype(str(FONT), size)
    f.set_variation_by_axes([weight])
    return f


def banner(logo: Image.Image, rounded: bool) -> Image.Image:
    """1280x640 README hero (and GitHub social preview when square-cornered)."""
    w, h = 1280, 640
    base = Image.new("RGB", (w, h), SHEET_NAVY)
    glow = Image.new("RGB", (w, h), SHEET_NAVY)
    d = ImageDraw.Draw(glow)
    d.ellipse((w * 0.55, -h * 0.5, w * 1.35, h * 0.7), fill=(52, 40, 52))
    d.ellipse((-w * 0.3, h * 0.45, w * 0.45, h * 1.5), fill=(26, 44, 58))
    base = Image.blend(base, glow.filter(ImageFilter.GaussianBlur(160)), 0.9)
    d = ImageDraw.Draw(base)
    for x in range(20, w, 32):
        for y in range(20, h, 32):
            d.point((x, y), fill=(44, 48, 68))

    base.paste(logo, ((w - logo.width) // 2, 92), logo)

    chip = font(26, 560)
    pads, gap = 22, 14
    widths = [d.textlength(t, font=chip) + pads * 2 for t in FORMATS]
    x = (w - sum(widths) - gap * (len(FORMATS) - 1)) / 2
    y = 438
    for t, cw in zip(FORMATS, widths):
        d.rounded_rectangle((x, y, x + cw, y + 50), radius=25, fill=(34, 38, 58), outline=(70, 76, 104), width=2)
        d.text((x + cw / 2, y + 25), t, font=chip, fill=(226, 229, 240), anchor="mm")
        x += cw + gap

    line = font(24, 420)
    d.text((w / 2, 540), "hosted  ·  proxy  ·  group  ·  air-gapped bundles  ·  one binary",
           font=line, fill=(150, 156, 182), anchor="mm")
    d.rectangle((0, h - 6, w, h), fill=ORANGE)

    if not rounded:
        return base
    mask = Image.new("L", (w, h), 0)
    ImageDraw.Draw(mask).rounded_rectangle((0, 0, w - 1, h - 1), radius=24, fill=255)
    out = base.convert("RGBA")
    out.putalpha(mask)
    return out


def main() -> None:
    sheet = Image.open(HERE / "source.webp").convert("RGB")
    CONSOLE.mkdir(parents=True, exist_ok=True)

    trim(sheet.crop(LOGO_LIGHT), WHITE, 16).save(HERE / "logo-light.png", optimize=True)
    trim(sheet.crop(LOGO_DARK), NAVY, 16).save(HERE / "logo-dark.png", optimize=True)
    mark(sheet, MARK_GOAT, NAVY, 512).save(HERE / "mark.png", optimize=True)

    logo = unmatte(sheet.crop(LOGO_DARK), SHEET_NAVY)
    banner(logo, True).save(HERE / "banner.png", optimize=True)
    banner(logo, False).save(HERE / "social-preview.png", optimize=True)

    hero = unmatte(sheet.crop(MASCOT_DARK), SHEET_NAVY)
    hero.save(CONSOLE / "login-hero.webp", lossless=True, method=6)
    head = face(Image.open(HERE / "face-source.webp"), 256)
    head.save(HERE / "face.png", optimize=True)
    head.save(HERE / "face.ico", sizes=[(n, n) for n in (16, 24, 32, 48, 64, 256)])

    mark(sheet, MARK_GOAT, WHITE, 64).save(CONSOLE / "mark-white.png", optimize=True)
    mark(sheet, MARK_G, NAVY, 64).save(CONSOLE / "favicon.png", optimize=True)

    spots = Image.open(HERE / "illustrations-source.webp").convert("RGB")
    for name, region in SPOTS.items():
        art = trim(spots.crop(region), WHITE, 8)
        art.thumbnail((360, 360), Image.LANCZOS)
        art.save((HERE if name == "docs" else CONSOLE) / f"{name}.webp", quality=86, method=6)


if __name__ == "__main__":
    main()
