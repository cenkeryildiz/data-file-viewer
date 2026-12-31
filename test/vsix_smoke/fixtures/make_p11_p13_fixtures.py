"""Synthetic PDFs for pdf_text_scripts.mjs (P11), pdf_tables_pages.mjs (P12), pdf_select_move.mjs (P13) and pdf_tags_redact.mjs (P13-3, P14-1), written at run time.

Usage:  python -I make_p11_p13_fixtures.py <outdir>
All pages are 400x300. Raw pages use non-embedded Helvetica with 500-unit widths (6 pt per character at 12 pt). Embedded
fonts are Type0/Identity-H written here from fontTools and the machine's own faces (never committed); a file whose face is
missing is not written, and glyphs.json names it, so that the test reports it instead of passing.
Needs fontTools and PyMuPDF from the myproject env, and the fonts macOS installs.
"""
import io
import json
import sys
import zlib
from pathlib import Path

import pymupdf
from fontTools import subset
from fontTools.ttLib import TTCollection, TTFont

OUT = Path(sys.argv[1])
SUPPLEMENTAL = Path("/System/Library/Fonts/Supplemental")
FONT = ("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths ["
        + "500 " * 256 + "] >>")
missing = {}
glyphs = {}


def stream(entries: str, data) -> bytes:
    data = data.encode("latin-1") if isinstance(data, str) else data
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


def document(name: str, contents: list, font: str = FONT, resources: str = "", catalog: str = "", annots: str = "",
             more: list = (), page_extra: str = "") -> None:
    """One page per content; objects 3.. are (page, content) pairs, `more` start at object 3 + 2 * pages."""
    kids = " ".join(f"{3 + 2 * i} 0 R" for i in range(len(contents)))
    objects = [f"<< /Type /Catalog /Pages 2 0 R {catalog} >>", f"<< /Type /Pages /Kids [{kids}] /Count {len(contents)} >>"]
    for i, content in enumerate(contents):
        extra = f"/Annots [{annots}]" if annots and i == 0 else ""
        objects.append(f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] {extra} {page_extra} /Contents {4 + 2 * i} 0 R "
                       f"/Resources << /Font << /F1 {font} >> {resources} >> >>")
        objects.append(stream("", content))
    write(name, objects + list(more))


def utf16(text: str) -> str:
    return text.encode("utf-16-be").hex().upper()


def cmap(name: str, spaces: str, body: str) -> str:
    return (f"/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /{name} def /CMapType 2 def "
            f"{spaces} {body} endcmap CMapName currentdict /CMap defineresource pop end end")


def type0(program: bytes, base: str, chars: str, first: int, codes: dict = None, encoding: str = "/Identity-H"):
    """Objects first.. of a CIDFontType2 (CID = GID) embedding `program`: font, CIDFont, descriptor, program, ToUnicode.
    Returns (objects, gid of each char). `codes` maps a char to its hex code when the code is not the gid."""
    font = TTFont(io.BytesIO(program))
    best, names, upm, head = font.getBestCmap(), font.getGlyphOrder(), font["head"].unitsPerEm, font["head"]
    gids = {c: font.getGlyphID(best[ord(c)]) for c in dict.fromkeys(chars)}
    widths = " ".join(f"{g} [{round(font['hmtx'][names[g]][0] * 1000 / upm)}]" for g in sorted(set(gids.values())))
    used = codes or {c: f"{g:04X}" for c, g in gids.items()}
    spaces = ("2 begincodespacerange <00> <7F> <8000> <FFFF> endcodespacerange" if codes and len({len(v) for v in used.values()}) > 1
              else "1 begincodespacerange <0000> <FFFF> endcodespacerange")
    unicode = cmap("Adobe-Identity-UCS", spaces,
                   f"{len(used)} beginbfchar " + " ".join(f"<{code}> <{utf16(c)}>" for c, code in used.items()) + " endbfchar")
    box = " ".join(str(round(v * 1000 / upm)) for v in (head.xMin, head.yMin, head.xMax, head.yMax))
    return [
        f"<< /Type /Font /Subtype /Type0 /BaseFont /{base} /Encoding {encoding} /DescendantFonts [{first + 1} 0 R] /ToUnicode {first + 4} 0 R >>",
        f"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{base} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> "
        f"/FontDescriptor {first + 2} 0 R /CIDToGIDMap /Identity /DW 1000 /W [{widths}] >>",
        f"<< /Type /FontDescriptor /FontName /{base} /Flags 4 /FontBBox [{box}] /ItalicAngle 0 /Ascent 905 /Descent -212 "
        f"/CapHeight 716 /StemV 80 /FontFile2 {first + 3} 0 R >>",
        stream(f"/Filter /FlateDecode /Length1 {len(program)}", zlib.compress(program)),
        stream("", unicode),
    ], gids


def show(chars: str, gids: dict, codes: dict = None) -> str:
    return "<" + "".join(codes[c] if codes else f"{gids[c]:04X}" for c in chars) + ">"


FOOT = "BT /F1 10 Tf 190 20 Td (page 1) Tj ET\n"

# ---------------------------------------------------------------- P11-2: one line per script face, in that face
# the line at baseline 220, a half-wide box right under it (so that the paragraph editor offers "Edit this line only"), a second line
SCRIPTS = {"he": (SUPPLEMENTAL / "Arial.ttf", "ArialMT", 0x5D0, "שלוםעיבראולמרחבא"),
           "th": (SUPPLEMENTAL / "Tahoma.ttf", "Tahoma", 0xE01, "กขคงสวัดีรบ"),
           "deva": (SUPPLEMENTAL / "Devanagari Sangam MN.ttc", "DevanagariSangamMN", 0x915, "कखगनमसतकि")}
for key, (path, base, probe, letters) in SCRIPTS.items():
    if not path.exists():
        missing[f"{key}.pdf"] = f"{path} is not installed"
        continue
    if path.suffix == ".ttc":
        buffer = io.BytesIO()
        TTCollection(path).fonts[0].save(buffer)
        program = buffer.getvalue()
    else:
        program = path.read_bytes()
    best = TTFont(io.BytesIO(program)).getBestCmap()
    if probe not in best or ord("a") not in best:
        missing[f"{key}.pdf"] = f"{path} lacks the script or Latin letters"
        continue
    lines = ["plain words here", "stays untouched"]
    font, gids = type0(program, base, "".join(lines), 5)
    content = (f"BT /F1 12 Tf 20 220 Td {show(lines[0], gids)} Tj ET\n0.6 g 20 196 40 16 re f 0 g\n"
               f"BT /F1 12 Tf 20 100 Td {show(lines[1], gids)} Tj ET\n")
    document(f"{key}.pdf", [content], font="5 0 R", more=font)
    face = TTFont(io.BytesIO(program))
    glyphs[key] = {c: face.getGlyphID(best[ord(c)]) for c in letters + "world" if ord(c) in best}
    if key == "he":
        arabic = "مرحبا"
        glyphs["ar"] = {c: face.getGlyphID(best[ord(c)]) for c in arabic if ord(c) in best}

# ---------------------------------------------------------------- P11-1: CID subset, mixed code widths, UseCMap, predefined CMap
ARIAL = SUPPLEMENTAL / "Arial.ttf"
if ARIAL.exists():
    rows = ["Hello world", "and more words follow here"]
    face = TTFont(ARIAL)
    options = subset.Options()
    options.layout_features, options.notdef_outline, options.glyph_names, options.hinting, options.retain_gids = [], True, False, False, True
    subsetter = subset.Subsetter(options)
    subsetter.populate(text="".join(rows))
    subsetter.subset(face)
    buffer = io.BytesIO()
    face.save(buffer)
    font, gids = type0(buffer.getvalue(), "ABCDEF+ArialMT", "".join(rows), 5)
    # the footer is in another font, so that the edited paragraph is alone in its face
    document("cid_subset.pdf", [f"BT /F1 12 Tf 14 TL 20 250 Td {show(rows[0], gids)} Tj T* {show(rows[1], gids)} Tj ET\n" + FOOT.replace("/F1", "/F2")],
             font=f"5 0 R /F2 {FONT}", more=font)

    program = ARIAL.read_bytes()
    text = "café mör and tea"
    best, full = TTFont(ARIAL).getBestCmap(), TTFont(ARIAL)
    gid = lambda c: full.getGlyphID(best[ord(c)])
    # one byte for ASCII, two bytes (8001..) for the accented letters
    wide = [c for c in dict.fromkeys(text) if ord(c) > 127]
    codes = {c: (f"{0x8001 + wide.index(c):04X}" if c in wide else f"{ord(c):02X}") for c in dict.fromkeys(text)}
    encoding = cmap("Mixed-H", "2 begincodespacerange <00> <7F> <8000> <FFFF> endcodespacerange",
                    f"{len(codes)} begincidchar " + " ".join(f"<{v}> {gid(c)}" for c, v in codes.items()) + " endcidchar")
    font, gids = type0(program, "ArialMT", text, 5, codes, "10 0 R")
    document("mixed.pdf", [f"BT /F1 12 Tf 20 250 Td {show(text, gids, codes)} Tj ET\n" + FOOT.replace("/F1", "/F2")],
             font=f"5 0 R /F2 {FONT}", more=font + [stream("/Type /CMap /CMapName /Mixed-H", encoding)])

    # UseCMap: the child builds on the base and overrides one code the base maps wrongly
    text = "alpha beta gamma"
    codes = {c: f"{0x100 + i:04X}" for i, c in enumerate(dict.fromkeys(text))}
    space = "1 begincodespacerange <0000> <FFFF> endcodespacerange"
    base_entries = " ".join(f"<{v}> {gid('z') if c == 'b' else gid(c)}" for c, v in codes.items())
    base = cmap("Base-H", space, f"{len(codes)} begincidchar {base_entries} endcidchar")
    child = cmap("Child-H", space, f"/Base-H usecmap 1 begincidchar <{codes['b']}> {gid('b')} endcidchar")
    font, gids = type0(program, "ArialMT", text, 5, codes, "11 0 R")
    document("usecmap.pdf", [f"BT /F1 12 Tf 20 250 Td {show(text, gids, codes)} Tj ET\n" + FOOT.replace("/F1", "/F2")],
             font=f"5 0 R /F2 {FONT}",
             more=font + [stream("/Type /CMap /CMapName /Base-H", base), stream("/Type /CMap /CMapName /Child-H /UseCMap 10 0 R", child)])
else:
    for name in ("cid_subset.pdf", "mixed.pdf", "usecmap.pdf"):
        missing[name] = f"{ARIAL} is not installed"

# a predefined CMap file is not shipped: refused by name
document("predefined.pdf", [f"BT /F1 12 Tf 20 250 Td <{utf16('Hello there')}> Tj ET\n"], font="5 0 R", more=[
    "<< /Type /Font /Subtype /Type0 /BaseFont /HeiseiMin-W3-UniJIS-UCS2-H /Encoding /UniJIS-UCS2-H /DescendantFonts [6 0 R] >>",
    "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /HeiseiMin-W3 /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 2 >> "
    "/FontDescriptor 7 0 R /DW 1000 >>",
    "<< /Type /FontDescriptor /FontName /HeiseiMin-W3 /Flags 4 /FontBBox [0 -120 1000 880] /ItalicAngle 0 /Ascent 880 /Descent -120 "
    "/CapHeight 700 /StemV 80 >>"])

# ---------------------------------------------------------------- P11-3: a fixed column of 19 characters (114 pt)
document("breaks.pdf", ["BT /F1 12 Tf 14 TL 20 250 Td (aaaa bbbb cccc dddd) Tj T* (aaaa bbbb cccc dddd) Tj ET\n" + FOOT])
CJK = {"ja": ["あいうえおかきくけこ", "さしすせそ。たち、つ"], "zh": ["天地玄黄宇宙洪荒日月", "盈昃辰宿列张。寒来、"]}
# PyMuPDF's own "cjk" font became a CFF collection in 2.x; these fixtures embed a TrueType program
face = TTFont(SUPPLEMENTAL / "Arial Unicode.ttf")
cjk = subset.Subsetter()
cjk.populate(text="".join("".join(rows) for rows in CJK.values()))
cjk.subset(face)
buffer = io.BytesIO()
face.save(buffer)
program, base = buffer.getvalue(), "ArialUnicodeMS"
for key, rows in CJK.items():
    font, gids = type0(program, base, "".join(rows), 5)
    document(f"cjk_{key}.pdf", [f"BT /F1 12 Tf 14 TL 20 250 Td {show(rows[0], gids)} Tj T* {show(rows[1], gids)} Tj ET\n"], font="5 0 R", more=font)

# ---------------------------------------------------------------- P12-2: the engine's own three-page book, and a tagged two-page one
HEAD, INTRO = "BT /F1 10 Tf 20 285 Td (head) Tj ET\n", "BT /F1 12 Tf 20 250 Td (intro) Tj ET\n"
LOW = ("BT /F1 12 Tf 14 TL 20 120 Td (aaaa bbbb cccc dddd eeee ffff gg) Tj T* (aaaa bbbb cccc dddd eeee fff) Tj "
       "T* (aaaa bbbb cccc dddd eeee fff) Tj T* (aaaa bbbb) Tj ET\n")
NUMBER = "BT /F1 12 Tf 100 45 Td (page {} of {}) Tj ET\n"
NEXT = "BT /F1 12 Tf 14 TL 20 250 Td (next one) Tj T* (next two) Tj ET\n"
FILLED = "BT /F1 12 Tf 14 TL 20 250 Td " + " ".join(
    f"(mmmm nnnn oooo kkkk llll {['hhhh ii', 'hhhh', 'hhh'][n % 3]}) Tj T*" for n in range(13)) + " ET\n"
document("book3.pdf", [HEAD + INTRO + LOW + NUMBER.format(1, 3), HEAD + FILLED + NUMBER.format(2, 3), HEAD + NEXT + NUMBER.format(3, 3)])
# the same kind of full first page, tagged: every block is marked content with its structure element
mark = lambda mcid, content: f"/P <</MCID {mcid}>> BDC\n{content}EMC\n"
tagged = [mark(0, HEAD) + mark(1, INTRO) + mark(2, LOW) + mark(3, NUMBER.format(1, 2)),
          mark(0, HEAD) + mark(1, NEXT) + mark(2, NUMBER.format(2, 2))]
elements = [(3, 0), (3, 1), (3, 2), (3, 3), (5, 0), (5, 1), (5, 2)]  # (page object, MCID), objects 9..15
document("book_tagged.pdf", tagged, catalog="/StructTreeRoot 7 0 R /MarkInfo << /Marked true >>", more=[
    "<< /Type /StructTreeRoot /K [" + " ".join(f"{9 + i} 0 R" for i in range(7)) + "] /ParentTree 8 0 R >>",
    "<< /Nums [0 [9 0 R 10 0 R 11 0 R 12 0 R] 1 [13 0 R 14 0 R 15 0 R]] >>",
    *[f"<< /Type /StructElem /S /P /P 7 0 R /Pg {page} 0 R /K {mcid} >>" for page, mcid in elements]])
# StructParents belongs to the page objects
raw = OUT / "book_tagged.pdf"
with pymupdf.open(raw) as doc:
    for i, page in enumerate(doc):
        doc.xref_set_key(page.xref, "StructParents", str(i))
    data = doc.tobytes()
raw.write_bytes(data)

# three tagged pages for continuation: header and page number are artifacts, each body paragraph is one P;
# in tagged_book_full.pdf page 2 is full, so that its own paragraph passes rows on to page 3
artifact = lambda content: f"/Artifact BMC\n{content}EMC\n"
for name, second in (("tagged_book.pdf", NEXT), ("tagged_book_full.pdf", FILLED)):
    bodies = [[INTRO, LOW], [second], [NEXT]]
    pages = [artifact(HEAD) + "".join(mark(n, body) for n, body in enumerate(held)) + artifact(NUMBER.format(i + 1, 3))
             for i, held in enumerate(bodies)]
    # objects 9 = StructTreeRoot, 10 = Document, 11 = ParentTree, 12.. = the P elements in reading order
    places = [(3 + 2 * i, i, n) for i, held in enumerate(bodies) for n in range(len(held))]  # (page object, page, MCID)
    refs = [f"{12 + k} 0 R" for k in range(len(places))]
    nums = " ".join(f"{i} [{' '.join(r for r, place in zip(refs, places) if place[1] == i)}]" for i in range(3))
    document(name, pages, catalog="/StructTreeRoot 9 0 R /MarkInfo << /Marked true >> /Lang (en)", more=[
        "<< /Type /StructTreeRoot /K 10 0 R /ParentTree 11 0 R /ParentTreeNextKey 3 >>",
        f"<< /Type /StructElem /S /Document /P 9 0 R /K [{' '.join(refs)}] >>",
        f"<< /Nums [{nums}] >>",
        *[f"<< /Type /StructElem /S /P /P 10 0 R /Pg {page} 0 R /K {mcid} >>" for page, _, mcid in places]])
    with pymupdf.open(OUT / name) as doc:
        for i, page in enumerate(doc):
            doc.xref_set_key(page.xref, "StructParents", str(i))
        data = doc.tobytes()
    (OUT / name).write_bytes(data)

# ---------------------------------------------------------------- P12-3: ruled tables (PDF coordinates)
rules = lambda *segments: "0.5 w " + " ".join(f"{a} {b} m {c} {d} l S" for a, b, c, d in segments) + "\n"
text = lambda x, y, s: f"BT /F1 12 Tf {x} {y} Td ({s}) Tj ET\n"
FOOT2 = "BT /F1 10 Tf 190 20 Td (page 1) Tj ET\n"
# a header spanning two columns, with a link exactly over its cell
header = (rules((20, 150, 220, 150), (20, 110, 220, 110), (20, 70, 220, 70), (20, 150, 20, 70), (220, 150, 220, 70), (120, 110, 120, 70))
          + text(26, 130, "head") + text(26, 90, "low") + text(126, 90, "right") + FOOT2)
document("cells_header.pdf", [header], annots="5 0 R", more=[
    "<< /Type /Annot /Subtype /Link /Rect [20 110 220 150] /Border [0 0 0] /A << /S /URI /URI (https://example.invalid/) >> >>"])
# a cell spanning two rows beside the grown one
document("cells_rows.pdf", [rules((20, 150, 220, 150), (120, 110, 220, 110), (20, 70, 220, 70), (20, 150, 20, 70), (120, 150, 120, 70), (220, 150, 220, 70))
                            + text(126, 130, "top") + text(126, 90, "low") + text(26, 90, "side") + FOOT2])
# columns: labels, right-aligned (edge 94), centred (centre 140), aligned at the decimal point (x 230)
grid = rules(*[(20, y, 260, y) for y in (220, 180, 140)], *[(x, 220, x, 140) for x in (20, 60, 100, 180, 260)])
document("cells_align.pdf", [grid + text(26, 200, "one") + text(26, 160, "two") + text(70, 200, "1250") + text(88, 160, "7")
                             + text(134, 200, "ab") + text(122, 160, "abcdef") + text(218, 200, "12.5") + text(224, 160, "3.25") + FOOT2])
for name, second in (("cells_tagged.pdf", ""), ("cells_disagree.pdf", "/A << /O /Table /ColSpan 2 >>")):
    content = (rules((20, 150, 220, 150), (20, 110, 220, 110), (20, 150, 20, 110), (120, 150, 120, 110), (220, 150, 220, 110))
               + f"/TD <</MCID 0>> BDC {text(26, 130, 'one')}EMC /TD <</MCID 1>> BDC {text(126, 130, 'two')}EMC\n" + FOOT2)
    document(name, [content], catalog="/StructTreeRoot 5 0 R", more=[
        "<< /Type /StructTreeRoot /K 6 0 R >>",
        "<< /Type /StructElem /S /Table /P 5 0 R /Pg 3 0 R /K 7 0 R /A << /O /Layout /BBox [20 110 220 150] >> >>",
        "<< /Type /StructElem /S /TR /P 6 0 R /Pg 3 0 R /K [8 0 R 9 0 R] >>",
        "<< /Type /StructElem /S /TD /P 7 0 R /Pg 3 0 R /K 0 >>",
        f"<< /Type /StructElem /S /TD /P 7 0 R /Pg 3 0 R /K 1 {second} >>"])

# ---------------------------------------------------------------- P12-4: two rows with a line below them, in a form 200 x 200
STACKED = ("BT /F1 12 Tf 10 180 Td (aaaa bbbb cccc dddd) Tj 0 -14 Td (eeee ffff gggg hhhh) Tj ET "
           "BT /F1 12 Tf 10 130 Td (below stays) Tj ET")
form = lambda body, res: stream(f"/Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << {res} >>", body)
FORM = form(STACKED, f"/Font << /F1 {FONT} >>")
# the same form twice: at (0, 50) and at (200, 50)
document("form_shared.pdf", ["q 1 0 0 1 0 50 cm /Fm Do Q q 1 0 0 1 200 50 cm /Fm Do Q\n"], resources="/XObject << /Fm 5 0 R >>", more=[FORM])
document("form_nested.pdf", ["q 1 0 0 1 0 50 cm /Outer Do Q\n"], resources="/XObject << /Outer 5 0 R >>",
         more=[form("q /Fm Do Q", "/XObject << /Fm 6 0 R >>"), FORM])
document("form_clip.pdf", ["q 0 170 400 130 re W n 1 0 0 1 0 50 cm /Fm Do Q\n"], resources="/XObject << /Fm 5 0 R >>", more=[FORM])

# ---------------------------------------------------------------- P13-1: a paragraph, an obstacle under it, a link on it, in a form
PARAGRAPH = LOW.replace("20 120 Td", "20 250 Td")
OBSTACLE = "0.6 g 20 130 200 16 re f 0 g\n"
document("move.pdf", [PARAGRAPH + OBSTACLE + FOOT])
document("move_link.pdf", [PARAGRAPH + FOOT], annots="5 0 R", more=[
    "<< /Type /Annot /Subtype /Link /Rect [20 246 80 262] /Border [0 0 0] /A << /S /URI /URI (https://example.invalid/) >> >>"])
document("move_form.pdf", ["q /Fm Do Q\n" + FOOT], resources="/XObject << /Fm 5 0 R >>", more=[
    stream(f"/Type /XObject /Subtype /Form /BBox [0 0 400 300] /Resources << /Font << /F1 {FONT} >> >>", PARAGRAPH)])
pixels = b"".join(bytes([x * 30, 255 - x * 30, 40 + y * 50]) for y in range(4) for x in range(8))
write("picture.pdf", [
    "<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources << /XObject << /Im1 5 0 R >> >> >>",
    stream("", "q 80 0 0 40 40 200 cm /Im1 Do Q\n"),
    stream("/Type /XObject /Subtype /Image /Width 8 /Height 4 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode",
           zlib.compress(pixels))])

# two pictures between two text rows that fill x 20 to 320, for aligning and for closing with unapplied changes
document("pictures.pdf", ["q 80 0 0 40 40 200 cm /Im1 Do Q\nq 40 0 0 40 200 100 cm /Im1 Do Q\n" + text(20, 262, "abcd " * 10) + text(20, 40, "wxyz " * 10)],
         resources="/XObject << /Im1 5 0 R >>",
         more=[stream("/Type /XObject /Subtype /Image /Width 8 /Height 4 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode", zlib.compress(pixels))])

# a picture with a row above it, two rows below it and a page number
document("picture_below.pdf", ["q 160 0 0 80 40 150 cm /Im1 Do Q\n" + text(40, 250, "above it") + text(40, 130, "first row below") + text(40, 116, "second row below") + text(200, 20, "7")],
         resources="/XObject << /Im1 5 0 R >>",
         more=[stream("/Type /XObject /Subtype /Image /Width 8 /Height 4 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode", zlib.compress(pixels))])

# ---------------------------------------------------------------- P13-4: a broken word, a compound, and Hebrew drawn beside Latin
document("words.pdf", [text(20, 250, "an exam-") + text(20, 236, "ple of a well-") + text(20, 222, "known and well known")])
# codes x y z mean alef bet gimel; drawn left to right as the page shows them: gimel bet alef
unicode = cmap("Rtl", "1 begincodespacerange <00> <FF> endcodespacerange",
               "7 beginbfchar <61> <0061> <62> <0062> <63> <0063> <20> <0020> <78> <05D0> <79> <05D1> <7A> <05D2> endbfchar")
document("rtl.pdf", [text(20, 250, "abc zyx")], font=FONT[:-2] + "/ToUnicode 5 0 R >>", more=[stream("", unicode)])

# ---------------------------------------------------------------- DR-28: words over a picture, one pixel per point
# the picture covers x 20 to 180, y 80 to 120 from the top; no pixel of it is near black
scan = bytes(v for y in range(40) for x in range(160) for v in (90 + x, 200, 120 + y))
document("scan.pdf", [text(20, 250, "above stays") + "q 160 0 0 40 20 180 cm /Im1 Do Q\n" + text(20, 196, "Zebrafish kept") + text(20, 140, "below stays")],
         resources="/XObject << /Im1 5 0 R >>",
         more=[stream("/Type /XObject /Subtype /Image /Width 160 /Height 40 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode", zlib.compress(scan))])

# ---------------------------------------------------------------- P13-3, P14-1: a tagged page with an untagged line, a tagged link,
# and a word that also stands in the tags, a tagged note, an editor's record and a drawing program's private data
SECRET = "Zebrafish"
line = lambda n, y, words: f"/P <</MCID {n}>> BDC\nBT /F1 12 Tf 20 {y} Td ({words}) Tj ET\nEMC\n"
element = lambda role, up, kids, more="": f"<< /Type /StructElem /S /{role} /P {up} 0 R /Pg 3 0 R /K {kids} {more} >>"
# tagged_record.pdf also holds a paragraph record another editor left; such a page is edited line by line only
for name, record in (("tagged.pdf", ""), ("tagged_record.pdf", f"/PDFStudioNativeParagraphs ({SECRET} kept)")):
    document(name, [line(0, 250, "aaaa bbbb cccc dddd") + line(1, 200, SECRET + " kept") + line(2, 100, "site") + "BT /F1 12 Tf 20 150 Td (loose) Tj ET\n"],
         catalog="/StructTreeRoot 5 0 R /MarkInfo << /Marked true >> /Lang (en)", annots="12 0 R 13 0 R",
         page_extra=f"/StructParents 0 {record} /PieceInfo << /Draw << /Private ({SECRET}) /LastModified (D:20260101) >> >>",
         more=["<< /Type /StructTreeRoot /K 6 0 R /ParentTree << /Nums [0 [7 0 R 9 0 R 10 0 R] 1 10 0 R 2 11 0 R] >> /ParentTreeNextKey 3 >>",
               "<< /Type /StructElem /S /Document /P 5 0 R /K [7 0 R 8 0 R 10 0 R 11 0 R] >>",
               element("P", 6, "0"),
               element("Sect", 6, "[9 0 R]", f"/ActualText ({SECRET} kept) /T ({SECRET})"),
               element("P", 8, "1"),
               element("Link", 6, "[2 << /Type /OBJR /Obj 12 0 R >>]"),
               element("Annot", 6, "<< /Type /OBJR /Obj 13 0 R >>", f"/Alt ({SECRET})"),
               "<< /Type /Annot /Subtype /Link /Rect [20 97 44 111] /Border [0 0 0] /StructParent 1 /A << /S /URI /URI (https://example.invalid/) >> >>",
               f"<< /Type /Annot /Subtype /Text /Rect [60 195 74 209] /StructParent 2 /Contents ({SECRET}) >>"])

(OUT / "glyphs.json").write_text(json.dumps({"glyphs": glyphs, "missing": missing}))
print(json.dumps({"missing": missing}))
