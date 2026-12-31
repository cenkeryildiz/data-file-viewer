"""Synthetic PDF for test/vsix_smoke/pdf_forms_bulk.mjs (P13-2), written at run time; nothing here is committed as a binary.

Usage:  python -I make_forms_bulk_fixtures.py <outdir>
forms.pdf (400x300): text fields first, second, net, tax, total and a two-button radio group "size" (Small, Large).
notes.pdf: fields memo (multi-line), line, and keep (already filled).
Every widget carries its appearance streams. Only dictionary keys that form.duplicate accepts are used. Standard library only.
"""
import sys
from pathlib import Path

OUT = Path(sys.argv[1])


def stream(entries: str, data: str) -> str:
    return f"<< {entries} /Length {len(data)} >>\nstream\n{data}\nendstream"


def box(content: str, w: int, h: int) -> str:
    return stream(f"/Type /XObject /Subtype /Form /BBox [0 0 {w} {h}] /Resources << >>", content)


def rect(x0: int, top: int, x1: int, bottom: int) -> str:  # displayed (y down) to PDF
    return f"/Rect [{x0} {300 - bottom} {x1} {300 - top}]"


# name: displayed rectangle
TEXT = {"first": (40, 40, 160, 58), "second": (200, 70, 320, 88), "net": (200, 130, 320, 148), "tax": (200, 160, 320, 178), "total": (200, 190, 320, 208)}
RADIO = (("Small", 120), ("Large", 160))  # export, displayed top; 14x14 at x 60

objects = ["<< /Type /Catalog /Pages 2 0 R /AcroForm 5 0 R >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>", None,
           stream("", "BT /F1 10 Tf 20 20 Td (Synthetic form) Tj ET\n"), None,
           "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"]


def add(body: str) -> int:
    objects.append(body)
    return len(objects)


fields, annots = [], []
for name, (x0, top, x1, bottom) in TEXT.items():
    ap = add(box("", x1 - x0, bottom - top))
    n = add(f"<< /Type /Annot /Subtype /Widget /FT /Tx /T ({name}) /P 3 0 R {rect(x0, top, x1, bottom)} /F 4 "
            f"/DA (/Helv 11 Tf 0 g) /AP << /N {ap} 0 R >> >>")
    fields.append(n)
    annots.append(n)
parent = add("")
kids = []
for export, top in RADIO:
    on, off = add(box("0 G 0.5 w 0.25 0.25 13.5 13.5 re S 0 g 4 4 6 6 re f", 14, 14)), add(box("0 G 0.5 w 0.25 0.25 13.5 13.5 re S", 14, 14))
    kids.append(add(f"<< /Type /Annot /Subtype /Widget /Parent {parent} 0 R /P 3 0 R {rect(60, top, 74, top + 14)} /F 4 /AS /Off "
                    f"/AP << /N << /{export} {on} 0 R /Off {off} 0 R >> >> >>"))
refs = lambda ns: " ".join(f"{n} 0 R" for n in ns)
objects[parent - 1] = f"<< /FT /Btn /Ff 49152 /T (size) /V /Off /Kids [{refs(kids)}] >>"
fields.append(parent)
annots += kids
objects[2] = (f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Annots [{refs(annots)}] "
              "/Resources << /Font << /F1 6 0 R >> >> >>")
objects[4] = f"<< /Fields [{refs(fields)}] /DR << /Font << /Helv 6 0 R >> >> /DA (/Helv 11 Tf 0 g) >>"

def write(name: str, objects: list) -> None:
    out, offsets = b"%PDF-1.7\n", []
    for n, body in enumerate(objects, 1):
        offsets.append(len(out))
        out += f"{n} 0 obj\n{body}\nendobj\n".encode("latin-1")
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    out += b"".join(f"{o:010d} 00000 n \n".encode() for o in offsets)
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    (OUT / name).write_bytes(out)


write("forms.pdf", objects)

# notes.pdf: a multi-line field, a single-line field and one that already holds a value and must keep it
NOTES = {"memo": (40, 40, 240, 120, "/Ff 4096"), "line": (40, 140, 240, 158, ""), "keep": (40, 180, 240, 198, "/V (Kept value)")}
font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
drawn = "/Tx BMC BT /Helv 11 Tf 2 5 Td (Kept value) Tj ET EMC"
entries = f"/Type /XObject /Subtype /Form /BBox [0 0 200 18] /Resources << /Font << /Helv 5 0 R >> >>"
widgets = [f"<< /Type /Annot /Subtype /Widget /FT /Tx /T ({name}) /P 3 0 R {rect(x0, top, x1, bottom)} /F 4 {extra} "
           f"/DA (/Helv 11 Tf 0 g){f' /AP << /N 9 0 R >>' if extra.startswith('/V') else ''} >>" for name, (x0, top, x1, bottom, extra) in NOTES.items()]
write("notes.pdf", ["<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R 7 0 R 8 0 R] /DR << /Font << /Helv 5 0 R >> >> /DA (/Helv 11 Tf 0 g) >> >>",
                    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Annots [6 0 R 7 0 R 8 0 R] /Resources << /Font << /F1 5 0 R >> >> >>",
                    stream("", "BT /F1 10 Tf 20 20 Td (Synthetic notes) Tj ET\n"), font, *widgets, stream(entries, drawn)])
