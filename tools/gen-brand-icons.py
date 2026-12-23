#!/usr/bin/env python3
"""Writes every Cordrust icon under app/assets/branding/gravecord (and the README's) from the drawings below.

The folder keeps gravecord's name, so merges from upstream stay simple. Needs rsvg-convert and Pillow.
Run it from anywhere: python3 tools/gen-brand-icons.py
"""
import io
import math
import pathlib
import struct
import subprocess

from PIL import Image

REPO = pathlib.Path(__file__).resolve().parent.parent
OUT = REPO / "app/assets/branding/gravecord"

CLAW = ("M416 168C384 106 318 78 240 82C140 88 74 162 74 256C74 352 144 430 246 430C322 430 386 396 418 338L318 310"
        "C298 332 272 344 242 342C194 338 164 302 164 256C164 208 196 172 244 168C274 166 300 178 318 200Z")
JOINT = "M244 340C246 378 266 410 298 428"
# The lower jaw is the claw right of the joint.
JAW_SIDE = "M244 340C246 378 266 410 298 428L298 500H500V300H244Z"
DEFS = """<defs>
<linearGradient id="bg" x1="36" y1="36" x2="476" y2="476" gradientUnits="userSpaceOnUse"><stop offset="0" stop-color="#222446"/><stop offset="1" stop-color="#141529"/></linearGradient>
<linearGradient id="claw" x1="100" y1="92" x2="420" y2="420" gradientUnits="userSpaceOnUse"><stop offset="0" stop-color="#5865F2"/><stop offset=".44" stop-color="#D9468F"/><stop offset=".78" stop-color="#F74C00"/><stop offset="1" stop-color="#FF8A4C"/></linearGradient>
</defs>"""
TILE = '<rect x="24" y="24" width="464" height="464" rx="108" fill="url(#bg)"/>'


def svg(body, box="0 0 512 512"):
    return f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{box}">{body}</svg>\n'


def claw(joint, eye):
    return (f'<path d="{CLAW}" fill="url(#claw)"/>'
            f'<path d="{JOINT}" fill="none" stroke="#181931" stroke-width="{joint}" stroke-linecap="round"/>'
            f'<circle cx="236" cy="256" r="{eye}" fill="#fff"/><circle cx="316" cy="256" r="{eye}" fill="#fff"/>')


APP = DEFS + TILE + f'<g transform="translate(8)">{claw(20, 30)}</g>'
# Up to 24px: the tile fills the canvas and the claw is larger.
SMALL = (DEFS + '<rect width="512" height="512" rx="112" fill="url(#bg)"/>'
         + f'<g transform="translate(-37 -43) scale(1.17)">{claw(28, 34)}</g>')


def mono(fill, name):
    """The mark in one colour, for the places that tint it: the joint is a gap."""
    return (f'<mask id="{name}" maskUnits="userSpaceOnUse" x="0" y="0" width="512" height="512">'
            f'<rect width="512" height="512" fill="#fff"/>'
            f'<path d="{JOINT}" fill="none" stroke="#000" stroke-width="26" stroke-linecap="round"/></mask>'
            f'<g fill="{fill}"><path d="{CLAW}" mask="url(#{name})"/>'
            f'<circle cx="236" cy="256" r="32"/><circle cx="316" cy="256" r="32"/></g>')


# Tray badges, in the 16-unit box of gravecord's tray drawings.
TRAY = {
    "tray": "",
    "tray-unread": '<circle cx="12.5" cy="12.5" r="3.5" fill="#DA3E44" stroke="#141529"/>',
    "tray-connected": '<circle cx="12.5" cy="12.5" r="3.5" fill="#269153"/><path fill="#fff" d="M10 11H11V12H14V11H15V14H14V13H11V14H10Z"/>',
    "tray-speaking": '<path fill="#43B581" d="M8 12H10V16H8Z M11 10H13V16H11Z M14 8H16V16H14Z"/><path fill="#fff" d="M8 12H10V13H8Z M11 10H13V11H11Z M14 8H16V9H14Z"/>',
    "tray-muted": '<circle cx="12" cy="12" r="4" fill="#DA3E44"/><path fill="#fff" d="M9 14L14 9L15 10L10 15Z"/>',
    "tray-deafened": '<rect x="8" y="8" width="8" height="8" rx="2" fill="#DA3E44"/><path fill="#fff" d="M9 12Q9 9 12 9Q15 9 15 12V15H13V12H14Q14 10 12 10Q10 10 10 12H11V15H9Z"/>',
}
TRAY_SIZES = {"": 16, "@1.25x": 20, "@1.33x": 21, "@1.4x": 22, "@1.5x": 24, "@1.8x": 29, "@2x": 32, "@2.5x": 40,
              "@3x": 48, "@4x": 64, "@5x": 80}

# "cordrust": c, o, r and d are gravecord's letters, u, s and t are drawn to match. (x, path)
O = "M5.5 3Q11 3 11 8.5Q11 14 5.5 14Q0 14 0 8.5Q0 3 5.5 3Z M5.5 6Q3 6 3 8.5Q3 11 5.5 11Q8 11 8 8.5Q8 6 5.5 6Z"
R = "M0 3H3V5Q5 2 8 3V6Q3 5 3 9V14H0Z"
LETTERS = [
    (0, "M10 4L8.5 6.5Q7 6 5.5 6Q3 6 3 8.5Q3 11 5.5 11Q7 11 8.5 10.5L10 13Q8 14 5.5 14Q0 14 0 8.5Q0 3 5.5 3Q8 3 10 4Z"),
    (11.5, O),
    (24, R),
    (33, "M8 0H11V14H8V13Q7 14 5 14Q0 14 0 8.5Q0 3 5 3Q7 3 8 4Z M5.5 6Q3 6 3 8.5Q3 11 5.5 11Q8 11 8 8.5Q8 6 5.5 6Z"),
    (46, R),
    (55, "M0 3H3V9Q3 11 5.5 11Q8 11 8 9V3H11V14H8V13Q7 14 5 14Q0 14 0 9Z"),
    (67.5, "M9.5 4L8.5 6.4Q7 5.8 5 5.8Q3.1 5.8 3.1 6.4Q3.1 7 5.2 7.2Q10 7.7 10 10.6Q10 14 5 14Q2 14 0 13L1 10.6Q3 11.3 5 11.3Q6.9 11.3 6.9 10.7Q6.9 10.1 4.9 9.9Q0 9.4 0 6.4Q0 3 5 3Q7.5 3 9.5 4Z"),
    (78.5, "M2 0H5V3H8V6H5V9.5Q5 11 6.5 11H8V14H6Q2 14 2 10V6H0V3H2Z"),
]
WORDMARK = "".join(f'<path fill="white" fill-rule="evenodd" transform="translate({x} 0)" d="{d}"/>' for x, d in LETTERS)


def render(source, size):
    png = subprocess.run(["rsvg-convert", "-w", str(size), "-h", str(size)], input=source.encode(), check=True,
                         capture_output=True).stdout
    return Image.open(io.BytesIO(png)).convert("RGBA")


def png(image):
    out = io.BytesIO()
    image.save(out, "PNG", optimize=True)
    return out.getvalue()


def write(path, data):
    path.write_bytes(data if isinstance(data, bytes) else data.encode())


def drawing(size):
    return svg(SMALL if size <= 24 else APP)


def ico(sizes):
    frames = [png(render(drawing(size), size)) for size in sizes]
    offset = 6 + 16 * len(frames)
    head = struct.pack("<3H", 0, 1, len(frames))
    for size, frame in zip(sizes, frames):
        head += struct.pack("<4B2H2I", size % 256, size % 256, 0, 0, 1, 32, len(frame), offset)
        offset += len(frame)
    return head + b"".join(frames)


def spinner():
    """2.4 s at 60 fps: the claw opens and snaps twice, then blinks."""
    def bump(t, start, end):
        return math.sin(math.pi * (t - start) / (end - start)) ** 2 if start < t < end else 0.0

    frames = []
    for index in range(144):
        t = index / 60
        jaw = 24 * bump(t, 0.15, 0.6) + 24 * bump(t, 0.6, 1.05) + 10 * bump(t, 1.9, 2.4)
        lid = 1 - 0.9 * bump(t, 1.4, 1.65)
        body = (DEFS + f'<clipPath id="jaw"><path d="{JAW_SIDE}"/></clipPath>'
                f'<mask id="arm" maskUnits="userSpaceOnUse" x="0" y="0" width="512" height="512">'
                f'<rect width="512" height="512" fill="#fff"/><path d="{JAW_SIDE}" fill="#000"/></mask>'
                + TILE + '<g transform="translate(8)">'
                f'<path d="{CLAW}" fill="url(#claw)" mask="url(#arm)"/>'
                f'<g transform="rotate({jaw:.3f} 262 384)"><path d="{CLAW}" fill="url(#claw)" clip-path="url(#jaw)"/>'
                f'<path d="{JOINT}" fill="none" stroke="#181931" stroke-width="20" stroke-linecap="round"/></g>'
                + "".join(f'<ellipse cx="{x}" cy="256" rx="30" ry="{30 * lid:.2f}" fill="#fff"/>' for x in (236, 316))
                + "</g>")
        frames.append(render(svg(body), 200))
    out = io.BytesIO()
    # 17, 17, 16 ms: exactly 2.4 s, and each frame rounds to one 60 fps tick.
    frames[0].save(out, "WEBP", save_all=True, append_images=frames[1:], loop=0, lossless=True, method=6,
                   duration=[(17, 17, 16)[i % 3] for i in range(144)])
    return out.getvalue()


def main():
    app = OUT / "app"
    write(app / "gravecord.svg", svg(APP))
    write(app / "gravecord_16.svg", svg(SMALL))
    for size in (16, 20, 24, 32, 40, 48, 64, 256):
        write(app / f"gravecord_{size}.png", png(render(drawing(size), size)))
    write(app / "gravecord.ico", ico((16, 20, 24, 32, 40, 48, 64, 256)))
    for size in (64, 128):
        write(OUT / f"installer/gravecord_{size}.png", png(render(drawing(size), size)))

    for name, badge in TRAY.items():
        source = {small: svg(f'{SMALL if small else APP}<g transform="scale(32)">{badge}</g>') for small in (True, False)}
        write(OUT / f"systemtray/svg/{name}.svg", source[True])
        for suffix, size in TRAY_SIZES.items():
            write(OUT / f"systemtray/win32/{name}{suffix}.png", png(render(source[size <= 24], size)))

    box = "66 72 368 368"
    for name in ("rail_home", "mark_16", "mark_20"):
        write(OUT / f"ui/{name}.svg", svg(mono("black", "gap"), box))
    write(REPO / "app/assets/icons/gravecord_mark.svg", svg(mono("currentColor", "gap"), box))
    login = svg(f'<g transform="scale({24 / 368:.6f}) translate(-66 -72)">{mono("white", "gap")}</g>'
                f'<g transform="translate(31 4.5) scale(1.05)">{WORDMARK}</g>', "0 0 124 24")
    write(OUT / "login/mark_and_wordmark.svg", login)
    write(OUT / "login/wordmark.svg", svg(WORDMARK, "0 0 87 14"))
    subprocess.run(["rsvg-convert", "-w", "496", "-h", "96", "-o", OUT / "login/preview.png"], input=login.encode(),
                   check=True)
    write(OUT / "spinner.webp", spinner())
    write(REPO / "docs/media/icon.svg", svg(APP))


if __name__ == "__main__":
    main()
