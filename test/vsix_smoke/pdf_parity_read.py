"""Reads page 1 of one PDF with PyMuPDF and prints what test/vsix_smoke/pdf_parity.mjs asserts on, as JSON (python -I pdf_parity_read.py file.pdf)."""
import json
import re
import sys

import pymupdf

d = pymupdf.open(sys.argv[1])
p = d[0]
r1 = lambda v: [round(x, 1) for x in v]
spans = [{"bbox": r1(s["bbox"]), "text": s["text"], "font": s["font"], "flags": s["flags"], "size": round(s["size"], 1), "color": s["color"], "origin": r1(s["origin"])}
         for b in p.get_text("dict")["blocks"] for l in b.get("lines", []) for s in l["spans"]]
lines = [[r1(l["bbox"]), "".join(s["text"] for s in l["spans"])] for b in p.get_text("dict")["blocks"] for l in b.get("lines", [])]
# every drawn glyph: [font, character, x, y, size]; a marker "drawn once" is one entry of its face
glyphs = [[t["font"], chr(c[0]), round(c[2][0], 1), round(c[2][1], 1), round(t["size"], 1), r1(t["dir"])] for t in p.get_texttrace() if t["type"] == 0 for c in t["chars"]]
# faux bold is fill+stroke text (Tr 2): PyMuPDF reports a second, stroked trace of the same glyphs
stroked = ["".join(chr(c[0]) for c in t["chars"]) for t in p.get_texttrace() if t["type"] != 0]
# These synthetic pages use one language span and one graphics-state resource.
content = p.read_contents()
tags = [token.decode() for token in re.findall(rb"/Lang\s*\(en-US\)|\bBDC\b|\bEMC\b", content)]
opacity = sorted({round(t["opacity"], 3) for t in p.get_texttrace() if t["chars"]})
print(json.dumps({"opacity": opacity, "tags": tags, "forms": len(p.get_xobjects()), "pages": len(d), "text": "".join(q.get_text() for q in d), "lines": lines, "spans": spans, "glyphs": glyphs, "stroked": stroked}))
