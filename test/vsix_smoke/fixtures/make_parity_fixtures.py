"""Synthetic PDFs for test/vsix_smoke/pdf_parity.mjs (A8 engine parity), written at run time; nothing here is committed as a binary.

Usage:  python -I make_parity_fixtures.py <outdir>
Writes (all 400x300 pt except enc_pdftex.pdf, 420x500 pt):
  latin.pdf         STYLE and SHAPING: a three-line Latin paragraph
  marker_big.pdf    MARKERS (a): a bullet (Symbol, 20 pt) larger than its 12 pt item text
  marker_zapf.pdf   MARKERS (b): a ZapfDingbats bullet (code "l") with no text of its own
  marker_turned.pdf MARKERS (c): a bullet turned 30 degrees, left of the item text
  enc_pdftex.pdf    ENCODING: pdfTeX Type1 (CMR10 subset), no /Encoding and no /ToUnicode
  form_xobject.pdf  FORMS: the paragraph sits in a Form XObject drawn once
  form_marked.pdf   FORMS: the paragraph sits in a marked-content span
  form_gs.pdf       FORMS: the paragraph is drawn under a graphics state with opacity 0.5
Hand-written PDFs use the standard library only; enc_pdftex.pdf needs pdflatex (DFV_PDFLATEX, else ~/texlive-dfv/2026/bin/universal-darwin)
and PyMuPDF (to strip the font's /ToUnicode and /Encoding, which pdfTeX writes or omits depending on its version).
Fonts are non-embedded base-14 faces with 500-unit widths (6 pt per character at 12 pt), the profile the paragraph editor already qualifies.
"""
import os
import subprocess
import sys
import tempfile
from pathlib import Path

OUT = Path(sys.argv[1])
SRC = Path(__file__).resolve().parent


def font(base: str, encoding: str = "/Encoding /WinAnsiEncoding") -> str:
    return f"<< /Type /Font /Subtype /Type1 /BaseFont /{base} {encoding} /FirstChar 0 /LastChar 255 /Widths [" + "500 " * 256 + "] >>"


F1 = font("Helvetica")
SYMBOL = font("Symbol", "/Encoding << /BaseEncoding /WinAnsiEncoding /Differences [183 /bullet] >>")  # code 183 reads as U+2022
ZAPF = font("ZapfDingbats", "")


def stream(entries: str, data: str) -> str:
    return f"<< {entries} /Length {len(data)} >>\nstream\n{data}\nendstream"


def write(name: str, objects: list) -> None:
    """Object n is objects[n-1]; the catalog is object 1."""
    out, offsets = b"%PDF-1.7\n", []
    for n, body in enumerate(objects, 1):
        offsets.append(len(out))
        out += f"{n} 0 obj\n{body}\nendobj\n".encode("latin-1")
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    out += b"".join(f"{o:010d} 00000 n \n".encode() for o in offsets)
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    (OUT / name).write_bytes(out)


def page(content: str, fonts: str = f"/F1 {F1}", extra_resources: str = "", more: list = ()) -> list:
    """Catalog, Pages, one 400x300 page and its content stream; `more` become objects 5, 6, ..."""
    return ["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources << /Font << {fonts} >> {extra_resources} >> >>",
            stream("", content), *more]


PARA = "BT /F1 12 Tf 14 TL 20 260 Td (Alpha beta gamma delta) Tj T* (epsilon zeta eta) Tj T* (iota kappa lambda mu) Tj ET\n"
ITEM = "BT /F1 12 Tf 14 TL 60 250 Td (aaaa bbbb cccc dddd eeee) Tj T* (ffff gggg hhhh iiii jjjj) Tj ET\n"

write("latin.pdf", page(PARA))
write("marker_big.pdf", page("BT /F2 20 Tf 1 0 0 1 40 250 Tm (\\267) Tj ET\n" + ITEM, fonts=f"/F1 {F1} /F2 {SYMBOL}"))
write("marker_zapf.pdf", page("BT /F3 12 Tf 1 0 0 1 40 250 Tm (l) Tj ET\n" + ITEM, fonts=f"/F1 {F1} /F3 {ZAPF}"))
write("marker_turned.pdf", page("q 0.866 0.5 -0.5 0.866 40 250 cm BT /F2 12 Tf 0 0 Td (\\267) Tj ET Q\n" + ITEM, fonts=f"/F1 {F1} /F2 {SYMBOL}"))

# ---- FORMS: the same paragraph inside a Form XObject drawn once, a marked-content span, and a graphics state with opacity ----
write("form_xobject.pdf", page("q /Fm1 Do Q\n", extra_resources="/XObject << /Fm1 5 0 R >>",
                               more=[stream(f"/Type /XObject /Subtype /Form /BBox [0 0 400 300] /Resources << /Font << /F1 {F1} >> >>", PARA)]))
write("form_inherited.pdf", page("q 2 Tc /Fm1 Do Q\n", extra_resources="/XObject << /Fm1 5 0 R >>",
                                 more=[stream(f"/Type /XObject /Subtype /Form /BBox [0 0 400 300] /Resources << /Font << /F1 {F1} >> >>", PARA)]))
write("form_marked.pdf", page("/Span << /Lang (en-US) >> BDC\n" + PARA + "EMC\n"))
write("form_gs.pdf", page("q /GS1 gs\n" + PARA + "Q\n", extra_resources="/ExtGState << /GS1 << /Type /ExtGState /ca 0.5 /CA 0.5 >> >>"))


# ---- ENCODING: pdfTeX Type1 (CMR10 subset). The text avoids ligatures, quotes and anything else whose code the built-in encoding
# gives another meaning, so a plain-letter edit is accepted; a typed " (Standard code 0x22, CMR's quotedblright) is not. ----
def pdftex() -> None:
    import pymupdf
    tex = os.environ.get("DFV_PDFLATEX") or str(Path.home() / "texlive-dfv/2026/bin/universal-darwin/pdflatex")
    with tempfile.TemporaryDirectory() as tmp:
        subprocess.run([tex, "-interaction=nonstopmode", "-halt-on-error", f"-output-directory={tmp}", str(SRC / "pdftex_opaque_encoding.tex")],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=tmp)
        doc = pymupdf.open(Path(tmp) / "pdftex_opaque_encoding.pdf")
        for x in range(1, doc.xref_length()):
            if doc.xref_get_key(x, "Subtype")[1] == "/Type1" and doc.xref_get_key(x, "BaseFont")[0] != "null":
                for key in ("Encoding", "ToUnicode"):
                    doc.xref_set_key(x, key, "null")
        doc.save(OUT / "enc_pdftex.pdf", garbage=4)


pdftex()
