"""Reads one PDF with PyMuPDF and prints what test/vsix_smoke/pdf_advanced.mjs asserts on, as JSON (python -I pdf_advanced_read.py file.pdf)."""
import json
import re
import sys

import pymupdf

d = pymupdf.open(sys.argv[1])
r2 = lambda v: [round(x, 1) for x in v]
p = d[0]
spans = [[r2(s["bbox"]), s["text"], s["font"], s["flags"], round(s["size"], 1)] for b in p.get_text("dict")["blocks"] for l in b.get("lines", []) for s in l["spans"]]
lines = [[r2(l["bbox"]), "".join(s["text"] for s in l["spans"])] for b in p.get_text("dict")["blocks"] for l in b.get("lines", [])]
# faux bold is fill+stroke text (Tr 2), which PyMuPDF reports as a second, stroked trace of the same glyphs
inked = [["".join(chr(c[0]) for c in t["chars"]), t["type"], t["font"]] for t in p.get_texttrace() if t["type"] != 0]
def inherited(x, key):
    """A field key as written, from the widget or its parents (radio groups keep /V and /Opt on the parent)."""
    while True:
        kind, value = d.xref_get_key(x, key)
        if kind != "null":
            return value.lstrip("/")
        kind, parent = d.xref_get_key(x, "Parent")
        if kind != "xref":
            return None
        x = int(parent.split()[0])


# what each widget renders: its appearance drawn into a copy of the page, then read as page text
baked = pymupdf.open(sys.argv[1])
if p.first_widget:
    baked.bake(annots=False, widgets=True)

widgets = []  # in /Annots order, which is the tab order when the page has no /Tabs
for w in p.widgets() or []:
    widgets.append({"name": w.field_name, "type": w.field_type_string, "value": str(w.field_value), "rect": r2(w.rect), "tip": w.field_label,
                    "flags": w.field_flags, "drawn": baked[0].get_text(clip=w.rect).strip(), "choices": list(w.choice_values or []),
                    "as": d.xref_get_key(w.xref, "AS")[1].lstrip("/"), "v": inherited(w.xref, "V"), "opt": inherited(w.xref, "Opt")})
tags = []  # structure elements: role, /T, children by /T, in file order
for x in range(1, d.xref_length()):
    try:
        o = d.xref_object(x, compressed=True)
    except Exception:
        continue
    if "/StructElem" in o:
        g = lambda k: (re.search(rf"/{k}\s*(/[A-Za-z0-9]+|\([^)]*\))", o) or [None, None])[1]
        kids = [int(n) for n in re.findall(r"(\d+) 0 R", (re.search(r"/K\s*(\[[^\]]*\]|\d+ 0 R)", o) or [None, ""])[1])]
        tags.append({"x": x, "S": g("S"), "T": (g("T") or "").strip("()"), "kids": kids})
for t in tags:
    t["kids"] = [next((u["T"] or u["S"] for u in tags if u["x"] == k), k) for k in t["kids"]]
# get_ocgs() "on" ignores the default configuration's /OFF list, so the state is read from /D directly
_d = lambda k: d.xref_get_key(d.pdf_catalog(), f"OCProperties/D/{k}")[1]
_off = {int(n) for n in re.findall(r"(\d+) 0 R", _d("OFF"))}
_on = {int(n) for n in re.findall(r"(\d+) 0 R", _d("ON"))}
layers = {v["name"]: (x in _on) or (_d("BaseState") != "/OFF" and x not in _off) for x, v in d.get_ocgs().items()}
print(json.dumps({"pages": len(d), "raw": p.read_contents().decode("latin-1"), "rect": r2(p.rect), "text": "".join(q.get_text() for q in d), "lines": lines, "spans": spans,
                  "stroked": inked, "images": [r2(i["bbox"]) for i in p.get_image_info()],
                  "paths": [{"rect": r2(x["rect"]), "fill": x.get("fill"), "stroke": x.get("color")} for x in p.get_drawings()],
                  "widgets": widgets, "layers": layers, "tags": tags}))
