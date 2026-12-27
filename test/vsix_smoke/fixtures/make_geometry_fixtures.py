"""Synthetic PDFs for test/vsix_smoke/pdf_geometry.mjs (P12-1), written at run time; nothing here is committed as a binary.

Usage:  python -I make_geometry_fixtures.py <outdir>
  rot0.pdf rot90.pdf rot180.pdf rot270.pdf  the same 400x300 source page shown at each /Rotate
  crop.pdf       /Rotate 270 with a CropBox offset from the MediaBox
  unit.pdf       /UserUnit 2
  axis.pdf       the edited row drawn a quarter turn to the left (an axis label)
  sideways.pdf   the same on a page shown at /Rotate 90, so that the row reads upright
  clip_polygon.pdf clip_rounded.pdf         the edited row inside a convex six-sided clip and inside a rounded box (curves)
Other text is upright in source axes. Fonts are non-embedded Helvetica with 500-unit widths (6 pt per character at 12 pt). Standard library only.
"""
import sys
from pathlib import Path

OUT = Path(sys.argv[1])
FONT = ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths ["
        + "500 " * 256 + "] >>")
# the edited row (x 60..192, baseline 150), a line far below it and a filled rectangle far above it
ROW = "BT /F1 12 Tf 60 150 Td (Quarterly revenue grew) Tj ET\n"
REST = "0.2 0.4 0.8 rg 270 220 50 30 re f 0 g BT /F1 12 Tf 60 60 Td (Footer stays here) Tj ET\n"
# only one row fits between y 140 and 170, and the right edge is at most x 240
POLYGON = "40 140 m 220 140 l 240 155 l 220 170 l 40 170 l 20 155 l h"
ROUNDED = ("48 140 m 212 140 l 216.4 140 220 143.6 220 148 c 220 162 l 220 166.4 216.4 170 212 170 c 48 170 l "
           "43.6 170 40 166.4 40 162 c 40 148 l 40 143.6 43.6 140 48 140 c h")


def write(name: str, content: str, page_extra: str = "") -> None:
    objects = ["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
               f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] {page_extra} /Contents 4 0 R /Resources << /Font << /F1 {FONT} >> >> >>",
               f"<< /Length {len(content)} >>\nstream\n{content}\nendstream"]
    out, offsets = b"%PDF-1.7\n", []
    for n, body in enumerate(objects, 1):
        offsets.append(len(out))
        out += f"{n} 0 obj\n{body}\nendobj\n".encode("latin-1")
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    out += b"".join(f"{o:010d} 00000 n \n".encode() for o in offsets)
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    (OUT / name).write_bytes(out)


for angle in (0, 90, 180, 270):
    write(f"rot{angle}.pdf", ROW + REST, f"/Rotate {angle}")
write("crop.pdf", ROW + REST, "/Rotate 270 /CropBox [30 20 390 280]")
write("unit.pdf", ROW + REST, "/UserUnit 2")
TURNED = ROW.replace("60 150 Td", "0 1 -1 0 200 90 Tm")
write("axis.pdf", TURNED + REST)
write("sideways.pdf", TURNED + REST, "/Rotate 90")
write("clip_polygon.pdf", f"q {POLYGON} W n\n{ROW}Q\n{REST}")
write("clip_rounded.pdf", f"q {ROUNDED} W n\n{ROW}Q\n{REST}")
