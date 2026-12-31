"""Independent PyMuPDF readback of synthetic packaged reflow fixtures."""
import hashlib
import json
import re
import sys

import pymupdf


def digest(data):
    return hashlib.sha256(data).hexdigest()


def actual_texts(content):
    """The /ActualText strings written in the page's own content, in order: the logical text as the file states it."""
    escapes = {b"n": b"\n", b"r": b"\r", b"t": b"\t", b"b": b"\b", b"f": b"\f"}
    plain = lambda m: bytes([int(m[1], 8) & 255]) if m[1][:1].isdigit() else escapes.get(m[1], m[1])
    out = []
    for hexa, literal in re.findall(rb"/ActualText\s*(?:<([0-9A-Fa-f\s]*)>|\(((?:\\.|[^\\)])*)\))", content, re.S):
        raw = bytes.fromhex(hexa.decode()) if hexa else re.sub(rb"\\([0-7]{1,3}|.)", plain, literal, flags=re.S)
        out.append(raw[2:].decode("utf-16-be") if raw.startswith(b"\xfe\xff") else raw.decode("latin-1"))
    return out


def tag_boxes(doc):
    """/BBox of every structure element that declares one (PDF coordinates)."""
    found = (re.search(r"/BBox\s*\[([^\]]*)\]", doc.xref_object(x, compressed=True)) for x in range(1, doc.xref_length())
             if "/StructElem" in doc.xref_object(x, compressed=True))
    return [[round(float(v), 2) for v in m[1].split()] for m in found if m]


def inspect(page):
    pixels = page.get_pixmap()
    # The synthetic box/picture/stamp paragraph and its growth fit in this rectangle.
    # Mask all its rows to compare everything else, including the footer and background.
    outside = pymupdf.Pixmap(pixels, 0)
    outside.set_rect(pymupdf.IRect(17, 35, 229, 151), (255, 255, 255))
    lines = []
    for block in page.get_text("dict")["blocks"]:
        for line in block.get("lines", []):
            spans = line["spans"]
            lines.append([round(spans[0]["origin"][1], 2), round(line["bbox"][0], 2),
                          "".join(s["text"] for s in spans).strip()])
    glyphs = []
    for trace in page.get_texttrace():
        if trace["type"] != 0:
            continue
        for char, glyph, (x, y), _ in trace["chars"]:
            if chr(char).isspace():
                continue
            glyphs.append(dict(char=chr(char), glyph=glyph, x=round(x, 2), y=round(y, 2),
                               font=trace["font"], size=round(trace["size"], 2)))
    graphics = [[drawing["type"], list(drawing["rect"]), drawing["fill"], drawing["color"]]
                for drawing in page.get_drawings()]
    images = [[list(i["bbox"]), i["digest"].hex()] for i in page.get_image_info(hashes=True)]
    # rotation / clip / crop geometry: text coordinates are in unrotated (source) axes; `shown` is where each word is displayed
    words = page.get_text("words", sort=True)
    shown = {w[4]: [c.x / page.rect.width, c.y / page.rect.height]
             for w in words for c in [(pymupdf.Rect(w[:4]) * page.rotation_matrix).tl * 0.5 + (pymupdf.Rect(w[:4]) * page.rotation_matrix).br * 0.5]}
    def on_screen(rect):  # normalised to the displayed page
        r = pymupdf.Rect(rect) * page.rotation_matrix
        return [r.x0 / page.rect.width, r.y0 / page.rect.height, r.x1 / page.rect.width, r.y1 / page.rect.height]
    shown_box = {w[4]: on_screen(w[:4]) for w in words}
    row_box = [on_screen(line["bbox"]) for block in page.get_text("dict")["blocks"] for line in block.get("lines", [])
               if "".join(s["text"] for s in line["spans"]).startswith("Quarterly")]
    rows = [[*(round(v, 2) for v in (*line["spans"][0]["origin"], *line["dir"])), "".join(s["text"] for s in line["spans"]).strip()]
            for block in page.get_text("dict")["blocks"] for line in block.get("lines", [])]
    rest = pymupdf.Pixmap(pixels, 0)
    for block in page.get_text("dict")["blocks"]:
        for line in block.get("lines", []):
            if line["spans"][0]["text"].startswith("Quarterly"):  # the edited row of the geometry fixtures: mask its full-width band
                x0, y0, x1, y1 = line["bbox"]
                turned = abs(line["dir"][1]) > 0.5  # a row drawn up or down the page has a full-height band
                band = (pymupdf.Rect(x0 - 2, 0, x1 + 2, page.cropbox.height) if turned else pymupdf.Rect(0, y0 - 2, page.cropbox.width, y1 + 2)) * page.rotation_matrix
                rest.set_rect(band.irect, (255, 255, 255))
    clips = [[round(v, 2) for v in d["scissor"]] + ["".join(i[0] for i in d["items"])]
             for d in page.get_drawings(extended=True) if d["type"] == "clip"]
    boxes = dict(rotate=page.rotation, cropbox=list(page.cropbox), unit=page.parent.xref_get_key(page.xref, "UserUnit")[1])
    ends = sorted([round(line["spans"][0]["origin"][1], 2), round(line["bbox"][0], 2), round(line["bbox"][2], 2),
                   "".join(s["text"] for s in line["spans"]).strip()]
                  for block in page.get_text("dict")["blocks"] for line in block.get("lines", []))
    links = [[[round(v, 2) for v in link["from"]], link.get("uri")] for link in page.get_links()]
    return dict(ends=ends, links=links, actual=actual_texts(page.read_contents()), tag_boxes=tag_boxes(page.parent), shown=shown, shown_box=shown_box, row_box=row_box, size=[page.rect.width, page.rect.height], rows=sorted(rows, key=lambda row: row[1]), rest=digest(rest.samples), clips=clips, boxes=boxes,
                lines=sorted(lines), glyphs=glyphs, words=words,
                graphics=graphics, images=images, raster=digest(pixels.samples), outside=digest(outside.samples),
                fonts=[[f[3], bool(f[0] and page.parent.extract_font(f[0])[3])] for f in page.get_fonts(full=True)])


with pymupdf.open(sys.argv[1]) as doc:
    print(json.dumps([inspect(page) for page in doc]))
