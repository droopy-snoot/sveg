"""Renders the SVGs into sveg.ico and sveg.res (linked into the exe by build.rs).

sveg.svg is the logo; sveg-small.svg is the same owl with heavier lines, used up to
32 px. Needs Pillow. Run it again after changing the art. It reads <rect>, <circle>
and <path> (absolute M L H V Q C Z) with a fill and a round stroke, and stops on
anything else.
"""
import io
import re
import struct
import xml.etree.ElementTree as ET
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw

HERE = Path(__file__).parent
SIZES = [16, 20, 24, 32, 48, 64, 256]
CANVAS = 1536  # Supersampled, then scaled down for antialiasing.


def bezier(points, t):
    while len(points) > 1:
        points = [
            (a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t)
            for a, b in zip(points, points[1:])
        ]
    return points[0]


def outline(d):
    """The points of a path, with curves flattened."""
    points, tokens = [], re.findall(r"[A-Za-z]|-?[\d.]+", d)
    at = lambda: float(tokens.pop(0))
    x = y = 0.0
    while tokens:
        command = tokens.pop(0)
        if command == "Z":
            continue
        if command in "ML":
            x, y = at(), at()
        elif command == "H":
            x = at()
        elif command == "V":
            y = at()
        elif command in "QC":
            curve = [(x, y)] + [(at(), at()) for _ in range(2 if command == "Q" else 3)]
            points += [bezier(curve, i / 48) for i in range(1, 49)]
            x, y = curve[-1]
            continue
        else:
            raise ValueError(f"unsupported path command {command}")
        points.append((x, y))
    return points


def stroke_line(draw, points, width, color):
    """A polyline with round caps and joins."""
    draw.line(points, color, round(width))
    r = width / 2
    for x, y in points:
        draw.ellipse((x - r, y - r, x + r, y + r), color)


def render(name):
    root = ET.parse(HERE / name).getroot()
    k = CANVAS / float(root.get("viewBox").split()[2])
    image = Image.new("RGBA", (CANVAS, CANVAS))
    draw = ImageDraw.Draw(image)
    tile = None
    for element in root:
        tag = element.tag.split("}")[-1]
        a = dict(element.attrib)
        fill = a.pop("fill")
        fill = None if fill == "none" else fill
        stroke = a.pop("stroke", None)
        width = float(a.pop("stroke-width", 0)) * k
        for cap in ("stroke-linecap", "stroke-linejoin"):
            if a.pop(cap, "round") != "round":
                raise ValueError("only round strokes are supported")
        if tag == "rect":
            box = (0, 0, float(a.pop("width")) * k - 1, float(a.pop("height")) * k - 1)
            radius = float(a.pop("rx")) * k
            draw.rounded_rectangle(box, radius, fill)
            # The first rectangle is the tile; nothing may stick out of it.
            if tile is None:
                tile = Image.new("L", image.size)
                ImageDraw.Draw(tile).rounded_rectangle(box, radius, 255)
        elif tag == "circle":
            x, y, r = (float(a.pop(n)) * k for n in ("cx", "cy", "r"))
            # SVG centers a stroke on the edge; Pillow draws it inside.
            r += width / 2
            draw.ellipse((x - r, y - r, x + r, y + r), fill, stroke, round(width))
        elif tag == "path":
            points = [(x * k, y * k) for x, y in outline(a.pop("d"))]
            if fill:
                draw.polygon(points, fill)
            if stroke:
                stroke_line(draw, points, width, stroke)
        else:
            raise ValueError(f"unsupported element {tag}")
        if a:
            raise ValueError(f"unsupported attributes {list(a)}")
    image.putalpha(ImageChops.multiply(image.getchannel("A"), tile))
    return image


def blob(image):
    """One icon image: PNG at 256, a 32-bit DIB with an empty mask below."""
    n = image.width
    if n == 256:
        out = io.BytesIO()
        image.save(out, "PNG")
        return out.getvalue()
    header = struct.pack("<IiiHHIIiiII", 40, n, 2 * n, 1, 32, 0, 0, 0, 0, 0, 0)
    pixels = image.transpose(Image.FLIP_TOP_BOTTOM).tobytes("raw", "BGRA")
    return header + pixels + bytes((n + 31) // 32 * 4 * n)


def entry(n, data, last):
    """A directory entry, ending in the file offset (ico) or the resource id (res)."""
    return struct.pack("<BBBBHHI", n % 256, n % 256, 0, 0, 1, 32, len(data)) + last


def resource(kind, ident, data):
    header = struct.pack("<IIHHHHIHHII", len(data), 32, 0xFFFF, kind, 0xFFFF, ident,
                         0, 0x1030, 0x0409, 0, 0)
    return header + data + bytes(-len(data) % 4)


large, small = render("sveg.svg"), render("sveg-small.svg")
blobs = [blob((small if n <= 32 else large).resize((n, n), Image.LANCZOS)) for n in SIZES]
start = struct.pack("<HHH", 0, 1, len(SIZES))

offset, entries = 6 + 16 * len(SIZES), b""
for n, data in zip(SIZES, blobs):
    entries += entry(n, data, struct.pack("<I", offset))
    offset += len(data)
(HERE / "sveg.ico").write_bytes(start + entries + b"".join(blobs))

# An empty resource marks a 32-bit .res file; then the images (3) and their group (14).
res = struct.pack("<IIHHHHIHHII", 0, 32, 0xFFFF, 0, 0xFFFF, 0, 0, 0, 0, 0, 0)
for i, data in enumerate(blobs):
    res += resource(3, i + 1, data)
group = start + b"".join(
    entry(n, data, struct.pack("<H", i + 1)) for i, (n, data) in enumerate(zip(SIZES, blobs))
)
(HERE / "sveg.res").write_bytes(res + resource(14, 1, group))
