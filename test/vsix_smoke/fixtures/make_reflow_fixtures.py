"""Synthetic PDFs for test/vsix_smoke/pdf_reflow_gains.mjs (RE-1 to RE-7), written at run time.

Usage:  python -I make_reflow_fixtures.py <outdir> [--tex]
Writes into <outdir> and prints one JSON line naming what was written and what could not be:
  re1_justified.pdf re2_marks.pdf re2b_symbols.pdf re4_stretch.pdf  pdfTeX pages, committed beside their .tex sources
                                                                    (copied; --tex rebuilds them here with pdflatex first)
  re3_box.pdf re3_picture.pdf re3_stamp.pdf re3_partial.pdf re5_book.pdf re6_clip.pdf re6_form.pdf   raw 400x300 pages, written here
  re7.pdf re7_donor.pdf   an Arial subset (fontTools) without s-cedilla and the euro sign; skipped when Arial.ttf is not installed
Standard library plus PyMuPDF (--tex, re2b patch) and fontTools (re7), both in the myproject env. Fonts of the raw pages are
non-embedded Helvetica with 500-unit widths (6 pt per character at 12 pt), the profile the paragraph editor already qualifies.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = Path(sys.argv[1])
TEX = ["re1_justified", "re2_marks", "re2b_symbols", "re4_stretch"]
ARIAL = Path("/System/Library/Fonts/Supplemental/Arial.ttf")
FONT = ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths ["
        + "500 " * 256 + "] >>")


# ---- pdfTeX pages (committed) ----
def build_tex() -> None:
    """pdflatex each source; the opaque-symbol page also gets the engine fixture's empty /ToUnicode on its CMSY/CMMI fonts."""
    import pymupdf
    tool = os.environ.get("DFV_PDFLATEX") or str(Path.home() / "texlive-dfv/2026/bin/universal-darwin/pdflatex")
    with tempfile.TemporaryDirectory() as tmp:
        for name in TEX:
            subprocess.run([tool, "-interaction=nonstopmode", "-halt-on-error", f"-output-directory={tmp}", str(HERE / f"{name}.tex")],
                           check=True, stdout=subprocess.DEVNULL, env={**os.environ, "SOURCE_DATE_EPOCH": "1700000000"})
            shutil.copyfile(Path(tmp) / f"{name}.pdf", OUT / f"{name}.pdf")
    doc = pymupdf.open(OUT / "re2b_symbols.pdf")
    empty = doc.get_new_xref()
    doc.update_object(empty, "<< >>")
    doc.update_stream(empty, b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /Empty def /CMapType 2 def "
                      b"1 begincodespacerange <00> <ff> endcodespacerange 1 beginbfchar <30> <> endbfchar endcmap "
                      b"CMapName currentdict /CMap defineresource pop end end", new=True)
    for x in range(1, doc.xref_length()):
        obj = doc.xref_object(x, compressed=True)
        if "/BaseFont" in obj and ("CMSY" in obj or "CMMI" in obj):
            doc.xref_set_key(x, "ToUnicode", f"{empty} 0 R")
    doc.save(OUT / "re2b_symbols.tmp", garbage=0, deflate=True)
    (OUT / "re2b_symbols.tmp").replace(OUT / "re2b_symbols.pdf")


# ---- raw PDFs ----
# (the same two writers as make_advanced_fixtures.py, which runs its fixtures on import and so cannot be imported)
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


def page(content: str, font: str = FONT, resources: str = "", more: list = ()) -> list:
    """Catalog, Pages, one 400x300 Page and its content stream; `more` become objects 5, 6, ..."""
    return ["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources << /Font << /F1 {font} >> {resources} >> >>",
            stream("", content.encode("latin-1")), *more]


# the P7 paragraph (four rows, 14 pt leading, left edge 20, first baseline 250) and a footer: the paragraph of the engine's own page tests
PARAGRAPH = ("BT /F1 12 Tf 14 TL 20 250 Td (aaaa bbbb cccc dddd eeee ffff gg) Tj T* (aaaa bbbb cccc dddd eeee fff) Tj "
             "T* (aaaa bbbb cccc dddd eeee fff) Tj T* (aaaa bbbb) Tj ET\n")
FOOTER = "BT /F1 10 Tf 190 20 Td (page 1) Tj ET\n"
# two columns of light pixels, one pink and one yellow: a background that is not one plain colour, 240 x 200 pt at (10, 90)
SWATCH = stream("/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8",
                bytes([0xF4, 0xDC, 0xE0, 0xFF, 0xF3, 0xC4]))
PLACED = "q 240 0 0 200 10 90 cm /Im1 Do Q\n"

# RE-3: the paragraph on a full-width filled box; on a picture; and under a stamp painted after it
write("re3_box.pdf", page("0.82 0.90 0.98 rg 0 90 400 200 re f\n0 g\n" + PARAGRAPH + FOOTER))
write("re3_picture.pdf", page(PLACED + PARAGRAPH + FOOTER, resources="/XObject << /Im1 5 0 R >>", more=[SWATCH]))
write("re3_stamp.pdf", page(PARAGRAPH + PLACED + FOOTER, resources="/XObject << /Im1 5 0 R >>", more=[SWATCH]))

write("re3_partial.pdf", page(PLACED.replace("240 0", "100 0") + PARAGRAPH + FOOTER,
                              resources="/XObject << /Im1 5 0 R >>", more=[SWATCH]))

# RE-5: page 1 is full to its footer (a four-row paragraph standing low under a header line and an intro line), page 2 starts with two rows
HEAD, INTRO = "BT /F1 10 Tf 20 285 Td (head) Tj ET\n", "BT /F1 12 Tf 20 250 Td (intro) Tj ET\n"
LOW = PARAGRAPH.replace("20 250 Td", "20 120 Td") + "BT /F1 12 Tf 100 45 Td (page 1 of 2) Tj ET\n"
NEXT = ("BT /F1 12 Tf 14 TL 20 250 Td (next one) Tj T* (next two) Tj ET\n" + "BT /F1 12 Tf 100 45 Td (page 2 of 2) Tj ET\n")
write("re5_book.pdf", [
    "<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << /Font << /F1 7 0 R >> >> /Contents 4 0 R >>",
    stream("", (HEAD + INTRO + LOW).encode()),
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>",
    stream("", (HEAD + NEXT).encode()), FONT])

# RE-6: a three-row paragraph inside a plot-area clip drawn as m l l l h (frame and a data line around it), and the same paragraph drawn by a form
ROWS = "BT /F1 12 Tf 14 TL 60 230 Td (Alpha beta gamma delta) Tj T* (epsilon zeta eta theta) Tj T* (iota kappa lambda mu) Tj ET\n"
write("re6_clip.pdf", page(
    "0.5 w 40 40 320 220 re S\nq 40 40 m 360 40 l 360 260 l 40 260 l h W n\n" + ROWS
    + "0.2 0.4 0.8 RG 1 w 60 70 m 150 110 l 250 90 l 340 130 l S\nQ\n" + FOOTER))
write("re6_form.pdf", page("q /Fm1 Do Q\n" + FOOTER, resources="/XObject << /Fm1 5 0 R >>",
                           more=[stream("/Type /XObject /Subtype /Form /BBox [0 0 400 300] /Resources << /Font << /F1 6 0 R >> >>", ROWS.encode()), FONT]))


# ---- RE-7: an Arial subset without s-cedilla and the euro sign ----
def arial(name: str, base_font: str) -> None:
    from fontTools import subset
    from fontTools.ttLib import TTFont
    text = "Hello world and more words follow\nhere in this short paragraph of\nplain text that ends now"
    keep = sorted(set(text.replace("\n", "") + "page 1"))
    font = TTFont(ARIAL)
    options = subset.Options()
    options.layout_features, options.notdef_outline, options.glyph_names, options.hinting = [], True, False, False
    subsetter = subset.Subsetter(options)
    subsetter.populate(text="".join(keep))
    subsetter.subset(font)
    import io
    buffer = io.BytesIO()
    font.save(buffer)
    program = buffer.getvalue()
    full = TTFont(ARIAL)
    upm = full["head"].unitsPerEm
    cmap, hmtx = full.getBestCmap(), full["hmtx"]
    widths = []
    for code in range(32, 256):
        char = bytes([code]).decode("cp1252", errors="replace")
        widths.append(round(hmtx[cmap[ord(char)]][0] * 1000 / upm) if char in keep and ord(char) in cmap else 0)
    rows = text.split("\n")
    content = "BT /F1 12 Tf 14 TL 20 250 Td " + " T* ".join(f"({r}) Tj" for r in rows) + " ET\n" + FOOTER
    descriptor = (f"<< /Type /FontDescriptor /FontName /{base_font} /Flags 32 /FontBBox [-665 -325 2000 1006] /ItalicAngle 0 "
                  "/Ascent 905 /Descent -212 /CapHeight 716 /StemV 80 /FontFile2 7 0 R >>")
    face = (f"<< /Type /Font /Subtype /TrueType /BaseFont /{base_font} /Encoding /WinAnsiEncoding /FirstChar 32 /LastChar 255 "
            f"/Widths [{' '.join(map(str, widths))}] /FontDescriptor 6 0 R >>")
    write(name, page(content, font="5 0 R", more=[face, descriptor,
                                                  stream(f"/Filter /FlateDecode /Length1 {len(program)}", zlib.compress(program))]))


written = []
if "--tex" in sys.argv:
    build_tex()
for name in TEX:
    if "--tex" not in sys.argv:
        shutil.copyfile(HERE / f"{name}.pdf", OUT / f"{name}.pdf")
    written.append(f"{name}.pdf")
written += ["re3_partial.pdf", "re3_box.pdf", "re3_picture.pdf", "re3_stamp.pdf", "re5_book.pdf", "re6_clip.pdf", "re6_form.pdf"]
skipped = {}
if ARIAL.exists():
    arial("re7.pdf", "ABCDEF+ArialMT")
    arial("re7_donor.pdf", "ABCDEF+ArialXSub")  # the original face is not installed under this name: a same-class installed face supplies the glyphs
    written += ["re7.pdf", "re7_donor.pdf"]
else:
    skipped["re7"] = f"{ARIAL} is not installed"
print(json.dumps({"written": written, "skipped": skipped}))
