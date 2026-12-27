"""Independent privacy checks for the P5 integration test (no engine code; synthetic data only).

python -I check_privacy_output.py build <outdir>          write the synthetic fixtures and fixtures.json
python -I check_privacy_output.py locate <pdf> <needle>   JSON: display-space rect of the first hit on page 0
python -I check_privacy_output.py verify <pdf> <spec.json> JSON: {"violations":[...]} (empty = clean)

Everything here reads the exported bytes with pikepdf, pypdf, PyMuPDF, pdfminer and pdftotext only.
"""
import json
import os
import re
import subprocess
import sys
import tempfile
import zlib

import pikepdf
import pymupdf

pymupdf.TOOLS.mupdf_display_errors(False)  # MuPDF repair notices on the hostile fixtures must not reach the JSON on stdout
S = "SENTINEL-REDACT-7Q"


# ---------------------------------------------------------------- a tiny PDF writer ----------
def stream(d, data, z=True):
    if z:
        data = zlib.compress(data)
        d += " /Filter /FlateDecode"
    return b"<< %s /Length %d >>\nstream\n" % (d.encode(), len(data)) + data + b"\nendstream"


def pdf(objs, root, info=None):
    out = bytearray(b"%PDF-1.7\n")
    off = {}
    for n in sorted(objs):
        off[n] = len(out)
        out += b"%d 0 obj\n" % n + objs[n] + b"\nendobj\n"
    size = max(objs) + 1
    xref = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f \n" % size
    for n in range(1, size):
        out += (b"%010d 00000 n \n" % off[n]) if n in off else b"0000000000 65535 f \n"
    tr = "/Size %d /Root %d 0 R" % (size, root) + (" /Info %d 0 R" % info if info else "")
    out += b"trailer\n<< %s >>\nstartxref\n%d\n%%%%EOF\n" % (tr.encode(), xref)
    return bytes(out), xref


def append(base, prev, objs, size, root, info=None):
    out = bytearray(base)
    off = {}
    for n in sorted(objs):
        off[n] = len(out)
        out += b"%d 0 obj\n" % n + objs[n] + b"\nendobj\n"
    xref = len(out)
    out += b"xref\n"
    for n in sorted(objs):
        out += b"%d 1\n%010d 00000 n \n" % (n, off[n])
    tr = "/Size %d /Root %d 0 R /Prev %d" % (size, root, prev) + (" /Info %d 0 R" % info if info else "")
    out += b"trailer\n<< %s >>\nstartxref\n%d\n%%%%EOF\n" % (tr.encode(), xref)
    return bytes(out)


def esc(t):
    return t.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")


def xmp(text):
    return stream("/Type /Metadata /Subtype /XML",
                  ("<?xpacket begin='' id='W5M0MpCehiHzreSzNTczkc9d'?><x:xmpmeta xmlns:x='adobe:ns:meta/'>"
                   "<rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'><rdf:Description>"
                   "<dc:creator xmlns:dc='http://purl.org/dc/elements/1.1/'><rdf:Seq><rdf:li>%s</rdf:li>"
                   "</rdf:Seq></dc:creator></rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end='w'?>" % text).encode(),
                  z=False)


FONT = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"


# ---------------------------------------------------------------- fixture: hidden data -------
def hidden_fixture():
    o = {}
    o[1] = (b"<< /Type /Catalog /Pages 2 0 R /Metadata 7 0 R /OpenAction 14 0 R /Outlines 19 0 R "
            b"/PieceInfo << /DFV << /LastModified (D:20260101000000Z) /Private (" + (S + "-PRIV").encode() + b") >> >> "
            b"/Names << /EmbeddedFiles << /Names [(att.txt) 13 0 R] >> /JavaScript << /Names [(doc) 14 0 R] >> >> "
            b"/AF [13 0 R] /AcroForm << /Fields [18 0 R] /DA (/Helv 0 Tf 0 g) >> "
            b"/OCProperties << /OCGs [8 0 R 9 0 R] /D << /ON [8 0 R] /OFF [9 0 R] /Order [8 0 R 9 0 R] >> >> >>")
    o[2] = b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>"
    o[3] = (b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Metadata 22 0 R /Annots [15 0 R 16 0 R 17 0 R 18 0 R 21 0 R] "
            b"/PieceInfo << /DFV << /Private (" + (S + "-PAGEPRIV").encode() + b") >> >> "
            b"/Resources << /Font << /F1 5 0 R >> /XObject << /Im1 10 0 R >> /Properties << /OC0 8 0 R /OC1 9 0 R >> >> >>")
    body = ("/OC /OC0 BDC BT /F1 12 Tf 72 740 Td (VISIBLE-LAYER-TEXT) Tj ET EMC\n"
            "/OC /OC1 BDC BT /F1 12 Tf 72 700 Td (%s-LAYER) Tj ET EMC\n"
            "BT /F1 12 Tf 72 660 Td (KEEP-ME-VISIBLE) Tj ET\n"
            "q BT /F1 12 Tf 3 Tr 72 620 Td (%s-INVISIBLE) Tj ET Q\n"
            "q 50 0 0 50 400 600 cm /Im1 Do Q\n" % (S, S))
    old = body + "BT /F1 12 Tf 72 560 Td (%s-OLD) Tj ET\n" % S
    o[4] = stream("", old.encode())
    o[5] = FONT
    o[6] = ("<< /Title (Hidden fixture) /Author (%s-AUTHOROLD) /Creator (%s-CREATOR) >>" % (S, S)).encode()
    o[7] = xmp(S + "-XMP")
    o[8] = b"<< /Type /OCG /Name (Visible layer) >>"
    o[9] = b"<< /Type /OCG /Name (Secret layer) >>"
    o[10] = stream("/Type /XObject /Subtype /Image /Width 8 /Height 8 /ColorSpace /DeviceGray /BitsPerComponent 8 /Metadata 11 0 R",
                   bytes(range(64)))
    o[11] = xmp(S + "-IMGXMP")
    o[12] = stream("/Type /EmbeddedFile /Subtype /text#2Fplain", (S + "-ATT secret attachment body").encode())
    o[13] = b"<< /Type /Filespec /F (att.txt) /UF (att.txt) /EF << /F 12 0 R /UF 12 0 R >> /AFRelationship /Data >>"
    o[14] = ("<< /S /JavaScript /JS (app.alert\\('%s-JS'\\);) >>" % S).encode()
    o[15] = (b"<< /Type /Annot /Subtype /Text /Rect [20 20 40 40] /Contents (" + (S + "-COMMENT").encode() +
             b") /T (reviewer) /Popup 21 0 R >>")
    o[16] = b"<< /Type /Annot /Subtype /FileAttachment /Rect [50 20 70 40] /FS 13 0 R /Name /PushPin /Contents (attached) >>"
    o[17] = (b"<< /Type /Annot /Subtype /Link /Rect [80 20 160 40] /Border [0 0 0] "
             b"/A << /S /JavaScript /JS (this.print\\(\\);%s-LINKJS) >> >>" % S.encode())
    o[18] = (b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /V (FIELD-KEPT) /Rect [200 20 300 40] /DA (/Helv 0 Tf 0 g) "
             b"/AA << /K << /S /JavaScript /JS (" + (S + "-FIELDJS").encode() + b") >> >> >>")
    o[19] = b"<< /Type /Outlines /First 20 0 R /Last 20 0 R /Count 1 >>"
    o[20] = b"<< /Title (" + (S + "-BOOKMARK").encode() + b") /Parent 19 0 R /Dest [3 0 R /Fit] >>"
    o[21] = b"<< /Type /Annot /Subtype /Popup /Rect [100 100 200 200] /Parent 15 0 R >>"
    o[22] = xmp(S + "-PAGEXMP")
    base, xref = pdf(o, 1, 6)
    rev2 = {4: stream("", body.encode()), 6: ("<< /Title (Hidden fixture) /Author (%s-AUTHOR) /Creator (%s-CREATOR) >>" % (S, S)).encode()}
    return append(base, xref, rev2, 23, 1, 6)


# ---------------------------------------------------------------- fixture: redaction ---------
def redact_page(base, rotate, with_irt=True, field="secretfield"):
    """Objects of one page whose secret items all lie inside two zones (native coordinates):
    zone A = [60 560 330 640], zone B = [290 395 360 445]. Controls lie outside."""
    f, im1, im2, im3, form, annot, popup, reply, widget, thumb, contents, page = [base + i for i in range(12)]
    o = {}
    o[f] = FONT
    o[im1] = stream("/Type /XObject /Subtype /Image /Width 16 /Height 16 /ColorSpace /DeviceGray /BitsPerComponent 8",
                    (S + "-IMG1" * 64)[:256].encode().ljust(256, b"."))
    o[im2] = stream("/Type /XObject /Subtype /Image /Width 40 /Height 40 /ColorSpace /DeviceGray /BitsPerComponent 8", bytes([0xA7]) * 1600, z=True)
    o[im3] = stream("/Type /XObject /Subtype /Image /Width 8 /Height 8 /ColorSpace /DeviceGray /BitsPerComponent 8", bytes([0x20]) * 64)
    o[form] = stream("/Type /XObject /Subtype /Form /BBox [0 0 200 40] /Resources << /Font << /F1 %d 0 R >> >>" % f,
                     ("BT /F1 12 Tf 2 10 Td (%s-FORM) Tj ET 0 0 1 rg 150 5 20 20 re f" % S).encode())
    o[annot] = (b"<< /Type /Annot /Subtype /Text /Rect [150 590 170 610] /Contents (" + (S + "-NOTE").encode() +
                b") /T (reviewer) /Popup %d 0 R >>" % popup)
    o[popup] = b"<< /Type /Annot /Subtype /Popup /Rect [400 400 500 500] /Parent %d 0 R >>" % annot
    o[reply] = (b"<< /Type /Annot /Subtype /Text /Rect [400 100 420 120] /Contents (" + (S + "-REPLY").encode() +
                b") /IRT %d 0 R /RT /R /T (other) >>" % annot)
    o[widget] = (b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (" + field.encode() + b") /V (" + (S + "-FIELD").encode() +
                 b") /Rect [70 605 170 625] /DA (/Helv 0 Tf 0 g) >>")
    o[thumb] = stream("/Width 16 /Height 16 /ColorSpace /DeviceGray /BitsPerComponent 8", (S + "-THUMB" * 64)[:256].encode().ljust(256, b"."))
    c = ("BT /F1 14 Tf 72 700 Td (KEEP-ME-VISIBLE) Tj ET\n"
         "BT /F1 14 Tf 72 600 Td /Span << /ActualText (%s-ACTUAL) >> BDC (%s-PAGE) Tj EMC ET\n"
         "BT /F1 14 Tf 340 600 Td (AFTER-MARK-KEPT) Tj ET\n"
         "q 1 0 0 1 70 565 cm /Fm1 Do Q\n"
         "q 30 0 0 30 200 575 cm /Im1 Do Q\n"
         "q 60 0 0 40 300 580 cm /Im2 Do Q\n"
         "q 40 0 0 40 100 300 cm /Im3 Do Q\n"
         "0.2 0.4 0.6 rg 301.37 401.73 30.19 33.11 re f\n"
         "2 w 280 420 m 350 420 l S\n"
         "1 0 0 rg 100 100 60 30 re f\n" % (S, S))
    o[contents] = stream("", c.encode())
    kids = [annot, widget] + ([reply, popup] if with_irt else [])
    o[page] = ("<< /Type /Page /Parent 2 0 R /Rotate %d /Contents %d 0 R /Thumb %d 0 R /Annots [%s] "
               "/Resources << /Font << /F1 %d 0 R >> /XObject << /Fm1 %d 0 R /Im1 %d 0 R /Im2 %d 0 R /Im3 %d 0 R >> >> >>"
               % (rotate, contents, thumb, " ".join("%d 0 R" % k for k in kids), f, form, im1, im2, im3)).encode()
    old = c + "BT /F1 14 Tf 72 540 Td (%s-OLD) Tj ET\n" % S
    return o, page, contents, old


def redact_fixture(rotations=(0, 90), same_field_name=False, crossing_stroke=False):
    o = {}
    pages = []
    olds = {}
    for i, rot in enumerate(rotations):
        objs, page, contents, old = redact_page(10 + 20 * i, rot, field="secretfield" + ("" if same_field_name else str(i)))
        o.update(objs)
        pages.append(page)
        olds[contents] = old
    for k in list(pages):
        o[k] = o[k].replace(b"/Parent 2 0 R", b"/Parent 2 0 R")
    o[1] = (b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [%s] /DA (/Helv 0 Tf 0 g) >> >>"
            % b" ".join(b"%d 0 R" % (10 + 20 * i + 8) for i in (reversed if same_field_name else list)(range(len(rotations)))))
    o[2] = ("<< /Type /Pages /Kids [%s] /Count %d /MediaBox [0 0 612 792] >>"
            % (" ".join("%d 0 R" % p for p in pages), len(pages))).encode()
    new = {k: o[k] for k in olds}
    for k, old in olds.items():
        o[k] = stream("", old.encode())
    base, xref = pdf(o, 1)
    # Revision 2 replaces each content stream with the version that has no "-OLD" text.
    rev2 = {}
    for i, rot in enumerate(rotations):
        _, _, contents, old = redact_page(10 + 20 * i, rot)
        content = old.split("BT /F1 14 Tf 72 540 Td")[0]
        if not crossing_stroke:
            content = content.replace("2 w 280 420 m 350 420 l S\n", "").replace("60 0 0 40 300 580 cm", "60 0 0 40 270 580 cm")
        rev2[contents] = stream("", content.encode())
    return append(base, xref, rev2, max(o) + 1, 1)


# ---------------------------------------------------------------- fixtures: refusal cases ----
def simple(content, font, extra=None, res="", annots=b""):
    o = {1: b"<< /Type /Catalog /Pages 2 0 R >>", 2: b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>",
         3: (b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R " + annots + b"/Resources << /Font << /F1 5 0 R >> " + res.encode() + b">> >>"),
         4: stream("", content.encode()), 5: font}
    o.update(extra or {})
    return pdf(o, 1)[0]


def refusal_fixtures():
    wide = (b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 32 /LastChar 126 /Widths ["
            + b" ".join([b"250"] * 95) + b"] >>")
    out = {}
    # A font set through an ExtGState (no Tf) with glyphs far narrower than the fallback the reader would assume.
    out["gs_font.pdf"] = simple("/GS1 gs BT 72 600 Td (%s-GS) Tj ET BT /F1 12 Tf 72 700 Td (KEEP-ME-VISIBLE) Tj ET" % S, FONT,
                                {6: wide, 7: b"<< /Type /ExtGState /Font [6 0 R 12] >>"}, "/ExtGState << /GS1 7 0 R >>")
    out["vertical.pdf"] = simple("BT /F1 12 Tf 100 600 Td <00410042004300440045> Tj ET BT /F2 12 Tf 72 700 Td (KEEP-ME-VISIBLE) Tj ET",
                                 b"<< /Type /Font /Subtype /Type0 /BaseFont /Arial /Encoding /Identity-V /DescendantFonts [6 0 R] >>",
                                 {6: b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Arial /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /DW 1000 >>",
                                  7: FONT}, "")
    out["rotated_text.pdf"] = simple("BT /F1 12 Tf 0 1 -1 0 300 500 Tm (%s-ROT) Tj ET BT /F1 12 Tf 72 700 Td (KEEP-ME-VISIBLE) Tj ET" % S, FONT)
    out["cmap_rksj.pdf"] = simple("BT /F1 12 Tf 72 600 Td (%s-CM) Tj ET BT /F2 12 Tf 72 700 Td (KEEP-ME-VISIBLE) Tj ET" % S,
                                  b"<< /Type /Font /Subtype /Type0 /BaseFont /MS-Mincho /Encoding /90ms-RKSJ-H /DescendantFonts [6 0 R] >>",
                                  {6: b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /MS-Mincho /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 2 >> /DW 250 >>",
                                   7: FONT}, "")
    out["marked.pdf"] = simple("BT /F1 12 Tf 72 600 Td (%s-MARKED) Tj ET" % S, FONT,
                               {6: b"<< /Type /Annot /Subtype /Redact /Rect [60 590 300 615] /QuadPoints [60 615 300 615 60 590 300 590] /IC [0 0 0] >>"},
                               annots=b"/Annots [6 0 R] ")
    # Two top-level fields of one name, the page-1 field listed first: a name-keyed deletion of the page-0 field's widget
    # would delete the page-1 field instead and keep the page-0 value.
    out["same_name_fields.pdf"] = redact_fixture(same_field_name=True)
    return out


# ---------------------------------------------------------------- fixtures: strokes and images -
STROKE_MARK = [290, 347, 360, 397]  # display rect of PDF [290 395 360 445] on the 612x792 page


def stroke_fixtures():
    """One page each: a rule near the mark [290 395 360 445], plus kept text. Names say where the rule lies."""
    keep = "BT /F1 14 Tf 72 700 Td (KEEP-ME-VISIBLE) Tj ET\n"
    rules = {
        "rule_inside": "2 w 300 420 m 350 420 l S",
        "rule_vertical_inside": "2 w 320 400 m 320 440 l S",
        "rule_scaled_inside": "q 2 0 0 2 0 0 cm 2 w 150 210 m 175 210 l S Q",
        "rule_edge_inside": "2 w 300 444 m 350 444 l S",
        "rule_on_edge": "2 w 300 445 m 350 445 l S",
        "rule_overhang": "2 w 300 420 m 400 420 l S",
        "rule_wide_outside": "8 w 300 449 m 350 449 l S",
        "rule_far_outside": "2 w 300 600 m 350 600 l S",
        "rect_stroked_inside": "2 w 300 400 40 30 re S",
    }
    out = {n + ".pdf": simple(keep + c + "\n", FONT) for n, c in rules.items()}
    # The same rule on a page shown rotated by 90 degrees: the mark is given in display space.
    out["rule_inside_rot90.pdf"] = simple(keep + rules["rule_inside"] + "\n", FONT, annots=b"/Rotate 90 ")
    return out


def rotated_mark(path):
    page = pymupdf.open(path)[0]
    h = page.mediabox.height
    r = pymupdf.Rect(290, h - 445, 360, h - 395) * page.rotation_matrix
    return [r.x0, r.y0, r.x1, r.y1]


def img_sample(i, j, n):
    """Sample of an 8x8 test image: a black diagonal among values that are never 0."""
    return bytes([0] * n) if i == j else bytes([(37 * (j * 8 + i) + 11 * k) % 250 + 1 for k in range(n)])


def image_fixtures():
    keep = "BT /F1 14 Tf 72 700 Td (KEEP-ME-VISIBLE) Tj ET\n"
    out = {}
    for name, cs, n in (("image_rgb", "/DeviceRGB", 3), ("image_gray", "/DeviceGray", 1), ("image_cmyk", "/DeviceCMYK", 4)):
        data = b"".join(img_sample(i, j, n) for j in range(8) for i in range(8))
        im = stream("/Type /XObject /Subtype /Image /Width 8 /Height 8 /ColorSpace %s /BitsPerComponent 8" % cs, data)
        out[name + ".pdf"] = simple(keep + "q 80 0 0 80 100 300 cm /Im1 Do Q\n", FONT, {6: im}, "/XObject << /Im1 6 0 R >>")
    return out


def cleared_checks(path, spec, bad):
    """Every sample whose centre lies under the mark is the redaction fill (black); every other sample is the original."""
    c = spec["image_cleared"]
    d = pymupdf.open(path)
    page = d[0]
    infos = page.get_image_info(xrefs=True)
    if len(infos) != 1:
        bad.append("expected one image, found %d" % len(infos))
        return
    pix = pymupdf.Pixmap(d, infos[0]["xref"])
    if (pix.width, pix.height, pix.n) != (8, 8, c["n"]):
        bad.append("image is %dx%d with %d channels" % (pix.width, pix.height, pix.n))
        return
    b = infos[0]["bbox"]
    r = c["rect"]
    cleared = 0
    for j in range(8):
        for i in range(8):
            x = b[0] + (i + 0.5) / 8 * (b[2] - b[0])
            y = b[1] + (j + 0.5) / 8 * (b[3] - b[1])
            inside = r[0] <= x <= r[2] and r[1] <= y <= r[3]
            got = bytes(pix.samples[(j * 8 + i) * pix.n:(j * 8 + i + 1) * pix.n])
            want = bytes([0] * pix.n) if inside else img_sample(i, j, pix.n)
            cleared += inside
            if got != want:
                bad.append("sample (%d,%d) is %s, expected %s (%s)" % (i, j, got.hex(), want.hex(), "under the mark" if inside else "outside the mark"))
    if not cleared:
        bad.append("no sample lies under the mark")


def marks_for(path):
    """Display-space (top-left origin, rotated) rects of zone A and B on every page."""
    d = pymupdf.open(path)
    out = []
    for n, page in enumerate(d):
        h = page.mediabox.height
        for z in ([60, 560, 330, 640], [290, 395, 360, 445]):
            r = pymupdf.Rect(z[0], h - z[3], z[2], h - z[1]) * page.rotation_matrix
            out.append({"page": n, "rect": [r.x0, r.y0, r.x1, r.y1]})
    return out


# ---------------------------------------------------------------- the independent checks -----
def variants(needle):
    b = needle.encode()
    return {"ascii": b, "utf16be": needle.encode("utf-16-be"), "utf16le": needle.encode("utf-16-le"),
            "hex-lower": b.hex().encode(), "hex-upper": b.hex().upper().encode()}


STR = re.compile(rb"\((?:\\.|[^\\()])*\)", re.S)
HEX = re.compile(rb"(?<!<)<([0-9A-Fa-f\s]+)>(?!>)")


def joined_strings(blob):
    """All literal and hex strings of a content stream, glued (a TJ splits words into pieces)."""
    out = bytearray()
    for m in re.finditer(rb"\((?:\\.|[^\\()])*\)|(?<!<)<[0-9A-Fa-f\s]+>(?!>)", blob, re.S):
        s = m.group(0)
        if s[:1] == b"(":
            t = re.sub(rb"\\([0-7]{1,3}|.)", lambda x: bytes([int(x.group(1), 8) & 255]) if x.group(1)[:1].isdigit() else x.group(1), s[1:-1])
            out += t
        else:
            h = re.sub(rb"\s", b"", s[1:-1])
            h += b"0" * (len(h) % 2)
            out += bytes.fromhex(h.decode())
    return bytes(out)


def all_blobs(path):
    """(label, bytes): the raw file, every object's serialisation and every decoded stream."""
    raw = open(path, "rb").read()
    blobs = [("raw file", raw)]
    with pikepdf.open(path) as p:
        for obj in p.objects:
            n = obj.objgen[0]
            if isinstance(obj, pikepdf.Stream):
                for kind, fn in (("decoded", obj.read_bytes), ("raw", obj.read_raw_bytes)):
                    try:
                        blobs.append(("object %d %s stream" % (n, kind), fn()))
                    except Exception:
                        pass
                blobs.append(("object %d dictionary" % n, repr(dict(obj.items())).encode()))
            else:
                blobs.append(("object %d" % n, obj.unparse()))
        blobs.append(("trailer", repr(dict(p.trailer.items())).encode()))
    return blobs


def walk(o, seen, fn, depth=0):
    if depth > 60:
        return
    if isinstance(o, pikepdf.Dictionary) or isinstance(o, pikepdf.Stream):
        d = o if isinstance(o, pikepdf.Dictionary) else o.stream_dict
        fn(d)
        for k in list(d.keys()):
            v = d[k]
            if isinstance(v, (pikepdf.Dictionary, pikepdf.Array, pikepdf.Stream)) and not v.is_indirect:
                walk(v, seen, fn, depth + 1)
    elif isinstance(o, pikepdf.Array):
        for v in o:
            if isinstance(v, (pikepdf.Dictionary, pikepdf.Array, pikepdf.Stream)) and not v.is_indirect:
                walk(v, seen, fn, depth + 1)


def kinds(path):
    """Counts of removable kinds over EVERY object in the file, reachable or not."""
    c = {k: 0 for k in ("EmbeddedFile", "EmbeddedFiles", "EF", "JavaScript", "JS", "OCG", "OCProperties", "Metadata", "Info",
                        "Text", "Popup", "FileAttachment", "Link", "Widget", "Outlines", "PieceInfo", "Thumb", "Redact", "Prev")}
    with pikepdf.open(path) as p:
        if "/Info" in p.trailer:
            c["Info"] += 1
        if "/Prev" in p.trailer:
            c["Prev"] += 1

        def see(d):
            for k in d.keys():
                key = str(k)[1:]
                if key in c:
                    c[key] += 1
            t = str(d.get("/Type", ""))
            s = str(d.get("/S", ""))
            sub = str(d.get("/Subtype", ""))
            if t == "/EmbeddedFile":
                c["EmbeddedFile"] += 1
            if t == "/OCG":
                c["OCG"] += 1
            if t == "/Metadata":
                c["Metadata"] += 1
            if s == "/JavaScript":
                c["JavaScript"] += 1
            if sub.startswith("/") and sub[1:] in ("Text", "Popup", "FileAttachment", "Link", "Widget", "Redact") and "/Rect" in d:
                c[sub[1:]] += 1

        for obj in p.objects:
            walk(obj, set(), see)
    raw = open(path, "rb").read()
    c["eof_markers"] = raw.count(b"%%EOF")
    c["startxref"] = raw.count(b"startxref")
    return c


def overlap(a, b):
    return min(a[2], b[2]) > max(a[0], b[0]) and min(a[3], b[3]) > max(a[1], b[1])


def text_checks(path, spec, bad):
    d = pymupdf.open(path)
    full = "\n".join(page.get_text() for page in d)
    texts = {"pymupdf": full}
    r = subprocess.run(["pdftotext", "-layout", path, "-"], capture_output=True, text=True)
    texts["pdftotext"] = r.stdout
    try:
        import pypdf
        texts["pypdf"] = "\n".join((pg.extract_text() or "") for pg in pypdf.PdfReader(path).pages)
    except Exception as e:  # noqa: BLE001
        bad.append("pypdf failed: %s" % e)
    try:
        from pdfminer.high_level import extract_text
        texts["pdfminer"] = extract_text(path)
    except Exception as e:  # noqa: BLE001
        bad.append("pdfminer failed: %s" % e)
    for name, t in texts.items():
        for needle in spec.get("absent", []):
            if needle in t.replace("\n", ""):
                bad.append("%s extracts %s" % (name, needle))
        for needle in spec.get("present", []):
            if needle not in t.replace("\n", "") and needle not in t:
                bad.append("%s lost the kept text %s" % (name, needle))
    # characters under each mark, by two extractors
    for m in spec.get("marks", []):
        page = d[m["page"]]
        for w in page.get_text("words"):
            if overlap(w[:4], m["rect"]):
                bad.append("PyMuPDF word %r under mark on page %d" % (w[4], m["page"]))
    r = subprocess.run(["pdftotext", "-bbox", path, "-"], capture_output=True, text=True)
    for pn, block in enumerate(re.split(r"<page ", r.stdout)[1:]):
        for w in re.finditer(r'<word xMin="([\d.]+)" yMin="([\d.]+)" xMax="([\d.]+)" yMax="([\d.]+)">([^<]*)</word>', block):
            box = [float(w.group(i)) for i in range(1, 5)]
            for m in spec.get("marks", []):
                if m["page"] == pn and overlap(box, m["rect"]):
                    bad.append("pdftotext word %r under mark on page %d" % (w.group(5), pn))


def render_checks(path, spec, bad):
    """Drop the redaction overlay streams from a copy, then the marked areas must be bare paper."""
    if not spec.get("marks"):
        return
    with tempfile.TemporaryDirectory() as tmp:
        stripped = os.path.join(tmp, "stripped.pdf")
        with pikepdf.open(path) as p:
            for page in p.pages:
                c = page.obj.get("/Contents")
                if isinstance(c, pikepdf.Array):
                    keep = [s for s in c if "/PCMark" not in s]
                    page.obj["/Contents"] = pikepdf.Array(keep)
                # An annotation left over would still be drawn: keep annotations in the render.
            p.save(stripped)
        d = pymupdf.open(stripped)
        for m in spec["marks"]:
            page = d[m["page"]]
            clip = pymupdf.Rect(*m["rect"])
            pix = page.get_pixmap(matrix=pymupdf.Matrix(3, 3), clip=clip, alpha=False)
            dark = sum(1 for i in range(0, len(pix.samples), pix.n) if min(pix.samples[i:i + pix.n]) < 240)
            if dark:
                bad.append("render: %d non-paper pixels remain under the mark on page %d at %s" % (dark, m["page"], [round(v) for v in m["rect"]]))


def image_checks(path, spec, bad):
    d = pymupdf.open(path)
    for m in spec.get("marks", []):
        page = d[m["page"]]
        mr = pymupdf.Rect(*m["rect"])
        for info in page.get_image_info(xrefs=True):
            ib = pymupdf.Rect(info["bbox"])
            inter = ib & mr
            if inter.is_empty:
                continue
            share = inter.get_area() / ib.get_area()
            pix = pymupdf.Pixmap(d, info["xref"])
            samples = pix.samples
            marker = sum(1 for i in range(0, len(samples), pix.n) if samples[i] == 0xA7)
            total = len(samples) // pix.n
            if share > 0.98:
                bad.append("image xref %d lies fully under a mark on page %d and is still drawn" % (info["xref"], m["page"]))
            elif marker > total * (1 - share) + 0.05 * total:
                bad.append("image xref %d keeps %d/%d original samples although %.0f%% lies under the mark" % (info["xref"], marker, total, share * 100))


def verify(path, spec):
    bad = []
    for needle in spec.get("absent", []):
        for label, blob in all_blobs(path):
            for name, v in variants(needle).items():
                if v in blob:
                    bad.append("%s contains %s (%s)" % (label, needle, name))
            if needle.encode() in joined_strings(blob):
                bad.append("%s contains %s across string pieces" % (label, needle))
    for token in spec.get("absent_tokens", []):
        for label, blob in all_blobs(path):
            if token.encode() in blob:
                bad.append("%s contains %s" % (label, token))
    k = kinds(path)
    for kind in spec.get("forbid", []):
        if k.get(kind):
            bad.append("%d object(s) of kind %s remain" % (k[kind], kind))
    if spec.get("single_revision") and (k["eof_markers"] != 1 or k["startxref"] != 1 or k["Prev"]):
        bad.append("file is not a single full rewrite: %d EOF, %d startxref, Prev=%d" % (k["eof_markers"], k["startxref"], k["Prev"]))
    if "info_equals" in spec:
        with pikepdf.open(path) as p:
            info = {str(k)[1:]: str(v) for k, v in p.trailer.get("/Info", pikepdf.Dictionary()).items()}
        if info != spec["info_equals"]:
            bad.append("Info is %r, expected %r" % (info, spec["info_equals"]))
    text_checks(path, spec, bad)
    render_checks(path, spec, bad)
    if "image_cleared" in spec:
        cleared_checks(path, spec, bad)
    image_checks(path, spec, bad)
    return {"violations": bad, "kinds": k}


def locate(path, needle):
    page = pymupdf.open(path)[0]
    hits = page.search_for(needle)
    return [hits[0].x0, hits[0].y0, hits[0].x1, hits[0].y1] if hits else None


def main(argv):
    cmd = argv[1]
    if cmd == "build":
        out = argv[2]
        os.makedirs(out, exist_ok=True)
        files = {
            "hidden.pdf": hidden_fixture(),
            "redact.pdf": redact_fixture(),
            "crossing_stroke.pdf": redact_fixture(crossing_stroke=True),
        }
        files.update(refusal_fixtures())
        files.update(stroke_fixtures())
        files.update(image_fixtures())
        for name, data in files.items():
            open(os.path.join(out, name), "wb").write(data)
        print(json.dumps({"marks": marks_for(os.path.join(out, "redact.pdf")), "rot90_mark": rotated_mark(os.path.join(out, "rule_inside_rot90.pdf"))}))
    elif cmd == "locate":
        print(json.dumps(locate(argv[2], argv[3])))
    elif cmd == "verify":
        print(json.dumps(verify(argv[2], json.load(open(argv[3])))))
    else:
        raise SystemExit("unknown command")


if __name__ == "__main__":
    main(sys.argv)
