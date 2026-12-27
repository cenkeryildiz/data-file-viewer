"""Synthetic PDFs for test/vsix_smoke/pdf_advanced.mjs (P7-P10), written at run time; nothing here is committed as a binary.

Usage:  python -I make_advanced_fixtures.py <outdir>
Writes p7.pdf p8.pdf p8_add.png p9.pdf p10_layers.pdf p10_table.pdf p10_merged.pdf (all 400x300 pt) and prints the object numbers
the test relies on. Everything except p9.pdf is raw PDF written here (standard library only); p9.pdf needs PyMuPDF for widgets.
Fonts are non-embedded Helvetica with 500-unit widths (6 pt per character at 12 pt), the profile the paragraph editor already qualifies.
"""
import json
import struct
import sys
import zlib
from pathlib import Path

FONT = ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths ["
        + "500 " * 256 + "] >>")
OUT = Path(sys.argv[1])


def stream(entries: str, data: bytes) -> bytes:
    return f"<< {entries} /Length {len(data)} >>\nstream\n".encode() + data + b"\nendstream"


def write(name: str, objects: list) -> None:
    """Object n is objects[n-1] (str or bytes); the catalog is object 1."""
    out, offsets = b"%PDF-1.7\n", []
    for n, body in enumerate(objects, 1):
        offsets.append(len(out))
        out += f"{n} 0 obj\n".encode() + (body.encode("latin-1") if isinstance(body, str) else body) + b"\nendobj\n"
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    out += b"".join(f"{o:010d} 00000 n \n".encode() for o in offsets)
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    (OUT / name).write_bytes(out)


def simple(content: str, resources: str = "", page_extra: str = "", catalog_extra: str = "", more: list = ()) -> list:
    """Catalog, Pages, one 400x300 Page and its content stream; `more` become objects 5, 6, ..."""
    return [f"<< /Type /Catalog /Pages 2 0 R {catalog_extra} >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R {page_extra} "
            f"/Resources << /Font << /F1 {FONT} >> {resources} >> >>",
            stream("", content.encode("latin-1")), *more]


# ---- P7: three paragraphs (style a word, centre, bullet list), room on the right for Add text, a footer ----
write("p7.pdf", simple(
    "BT /F1 12 Tf 14 TL 20 260 Td (Alpha beta gamma delta) Tj T* (epsilon zeta eta theta) Tj T* (iota kappa lambda mu) Tj ET\n"
    "BT /F1 12 Tf 14 TL 20 190 Td (Centre this paragraph now) Tj T* (second line is short) Tj ET\n"
    "BT /F1 12 Tf 14 TL 20 120 Td (Bullet item first line here) Tj T* (and its second line) Tj ET\n"
    "BT /F1 10 Tf 190 20 Td (page 1) Tj ET\n"))

# ---- P8: an 8x4 RGB picture placed 80x40 pt at (40,200) in PDF space (displayed 40..120 x 60..100) and a blue filled rectangle, each in its own q...Q and no text: the object editor's grammar refuses any page with other marks or text ----
pixels = b"".join(bytes([x * 30, 255 - x * 30, 40 + y * 50]) for y in range(4) for x in range(8))
write("p8.pdf", simple(
    "q 80 0 0 40 40 200 cm /Im1 Do Q\nq 0.2 0.4 0.8 rg 220 120 100 60 re f Q\n",
    resources="/XObject << /Im1 5 0 R >>",
    more=[stream("/Type /XObject /Subtype /Image /Width 8 /Height 4 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode",
                 zlib.compress(pixels))]))


def png(w: int, h: int) -> bytes:
    def chunk(kind: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    rows = b"".join(b"\0" + b"".join(bytes([x * 255 // w, y * 255 // h, 160]) for x in range(w)) for y in range(h))
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


(OUT / "p8_add.png").write_bytes(png(96, 48))

# ---- P10-2: layers "Notes" (object 5) and "Background" (6); tags Document 8 > H1 9, P 10, P 11; ParentTree 12 ----
write("p10_layers.pdf", simple(
    "/OC /OC2 BDC 0.93 0.96 1 rg 10 10 380 280 re f EMC\n"
    "/H1 << /MCID 0 >> BDC BT /F1 18 Tf 20 260 Td (Heading One) Tj ET EMC\n"
    "/P << /MCID 1 >> BDC BT /F1 12 Tf 20 230 Td (First paragraph body text.) Tj ET EMC\n"
    "/P << /MCID 2 >> BDC BT /F1 12 Tf 20 200 Td (Second paragraph body text.) Tj ET EMC\n"
    "/OC /OC1 BDC BT /F1 12 Tf 20 120 Td (Notes layer text) Tj ET EMC\n",
    resources="/Properties << /OC1 5 0 R /OC2 6 0 R >>", page_extra="/StructParents 0",
    catalog_extra="/Lang (en-US) /MarkInfo << /Marked true >> /StructTreeRoot 7 0 R "
                  "/OCProperties << /OCGs [5 0 R 6 0 R] /D << /Order [5 0 R 6 0 R] /BaseState /ON >> >>",
    more=["<< /Type /OCG /Name (Notes) >>", "<< /Type /OCG /Name (Background) >>",
          "<< /Type /StructTreeRoot /K 8 0 R /ParentTree 12 0 R /ParentTreeNextKey 1 >>",
          "<< /Type /StructElem /S /Document /P 7 0 R /K [9 0 R 10 0 R 11 0 R] >>",
          "<< /Type /StructElem /S /H1 /P 8 0 R /Pg 3 0 R /K 0 /T (Heading) >>",
          "<< /Type /StructElem /S /P /P 8 0 R /Pg 3 0 R /K 1 /T (Para one) >>",
          "<< /Type /StructElem /S /P /P 8 0 R /Pg 3 0 R /K 2 /T (Para two) >>",
          "<< /Nums [0 [9 0 R 10 0 R 11 0 R]] >>"]))

# ---- P10-3: a 2x2 grid of separate rules (x 10/200/390, y 270/200/120), a three-line paragraph in the top-left cell ----
EDGES = "0.5 w 10 270 m 390 270 l S 10 200 m 390 200 l S 10 120 m 390 120 l S 10 270 m 10 120 l S 390 270 m 390 120 l S\n"
CELLS = ("BT /F1 12 Tf 14 TL 16 255 Td (Alpha beta gamma delta) Tj T* (epsilon zeta eta theta) Tj T* (iota kappa lambda mu) Tj ET\n"
         "BT /F1 12 Tf 216 255 Td (Neighbour cell stays) Tj ET\nBT /F1 12 Tf 16 160 Td (Second row A) Tj ET\n"
         "BT /F1 12 Tf 216 160 Td (Second row B) Tj ET\nBT /F1 12 Tf 16 100 Td (Caption below table) Tj ET\n"
         "BT /F1 10 Tf 190 20 Td (page 1) Tj ET\n")
write("p10_table.pdf", simple(EDGES + "200 270 m 200 120 l S\n" + CELLS))
# no middle rule in the top row: the top cell spans both columns, a grid line of the row below runs through it (refused by name)
write("p10_merged.pdf", simple(EDGES + "200 200 m 200 120 l S\n" + CELLS))


# ---- P9: text, text, checkbox, radio group (two buttons), dropdown; PyMuPDF writes the widgets and their appearances ----
def forms() -> None:
    import pymupdf
    doc = pymupdf.open()
    page = doc.new_page(width=400, height=300)
    for label, y in (("Name", 54), ("City", 84), ("Agree", 112), ("Size", 142), ("Country", 194)):
        page.insert_text((20, y), label, fontsize=11, fontname="helv")

    def add(name, kind, rect, **props):
        w = pymupdf.Widget()
        w.field_name, w.field_type, w.rect = name, kind, pymupdf.Rect(rect)
        for k, v in props.items():
            setattr(w, k, v)
        page.add_widget(w)

    add("name", pymupdf.PDF_WIDGET_TYPE_TEXT, (120, 40, 300, 58), text_fontsize=11)
    add("city", pymupdf.PDF_WIDGET_TYPE_TEXT, (120, 70, 300, 88), text_fontsize=11)
    add("agree", pymupdf.PDF_WIDGET_TYPE_CHECKBOX, (120, 100, 134, 114))
    add("country", pymupdf.PDF_WIDGET_TYPE_COMBOBOX, (120, 180, 300, 198), choice_values=["France", "Spain", "Turkey"], text_fontsize=11)

    def box(content: bytes) -> int:
        x = doc.get_new_xref()
        doc.update_object(x, "<< /Type /XObject /Subtype /Form /BBox [0 0 14 14] /Resources << >> >>")
        doc.update_stream(x, content, new=True)
        return x

    parent = doc.get_new_xref()
    doc.update_object(parent, "<< >>")
    kids = []
    for export, x in (("Small", 120), ("Large", 180)):
        on, off = box(b"0 G 0.5 w 0.25 0.25 13.5 13.5 re S 0 g 4 4 6 6 re f"), box(b"0 G 0.5 w 0.25 0.25 13.5 13.5 re S")
        k = doc.get_new_xref()
        doc.update_object(k, f"<< /Type /Annot /Subtype /Widget /Parent {parent} 0 R /P {page.xref} 0 R /Rect [{x} 156 {x + 14} 170] /F 4 "
                             f"/AS /Off /AP << /N << /{export} {on} 0 R /Off {off} 0 R >> >> >>")
        kids.append(k)
    doc.update_object(parent, "<< /FT /Btn /Ff 49152 /T (size) /V /Off /Kids [" + " ".join(f"{k} 0 R" for k in kids) + "] >>")
    annots = doc.xref_get_key(page.xref, "Annots")[1]
    doc.xref_set_key(page.xref, "Annots", annots[:-1] + " " + " ".join(f"{k} 0 R" for k in kids) + "]")
    fields = doc.xref_get_key(doc.pdf_catalog(), "AcroForm/Fields")[1]
    doc.xref_set_key(doc.pdf_catalog(), "AcroForm/Fields", fields[:-1] + f" {parent} 0 R]")
    doc.save(OUT / "p9.pdf", garbage=0)


forms()
print(json.dumps({"layers": {"Notes": 5, "Background": 6}, "tags": {"H1": 9, "P1": 10, "P2": 11, "Document": 8}}))
