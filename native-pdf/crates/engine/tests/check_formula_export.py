"""Independent check of formula exports (PyMuPDF only; no engine code).

python -I check_formula_export.py <exported.pdf> [<more.pdf> ...]
The fixture page has an ordinary content stream (a blue square) and no fonts. For each PDF: the original
content stream is unchanged, no font resources exist, the formula adds vector fills only (no text), the
rasterised ink box equals the vector box within 0.5 pt, and the ink lies inside the recorded form bbox.
"""
import json
import sys

import pymupdf

SQUARE = (10.0, 10.0, 50.0, 50.0)  # the fixture's own blue rectangle, top-left origin flipped below
SCALE = 8


def ink_box(page):
    pix = page.get_pixmap(matrix=pymupdf.Matrix(SCALE, SCALE), alpha=False)
    xs, ys = [], []
    s = pix.samples
    n = pix.n
    for y in range(pix.height):
        row = s[y * pix.stride:(y + 1) * pix.stride]
        for x in range(pix.width):
            r, g, b = row[x * n], row[x * n + 1], row[x * n + 2]
            if r < 90 and g < 90 and b < 90:
                xs.append(x)
                ys.append(y)
    assert xs, "no formula ink found"
    return (min(xs) / SCALE, min(ys) / SCALE, (max(xs) + 1) / SCALE, (max(ys) + 1) / SCALE)


def check(path):
    with pymupdf.open(path) as doc:
        page = doc[0]
        assert page.get_fonts() == [], "a font was added"
        assert page.get_text().strip() == "", "formula must not add text"
        assert len(doc[0].get_contents()) == 3, "isolating q, original stream, placement"
        original = doc.xref_stream(page.get_contents()[1]).decode()
        assert original == "0 0 1 rg 10 10 40 40 re f", original
        drawings = [d for d in page.get_drawings() if d["fill"] != (0.0, 0.0, 1.0)]
        assert drawings and all(d["fill"] is not None and d["color"] is None for d in drawings), "fills only"
        vec = pymupdf.Rect()
        for d in drawings:
            vec |= d["rect"]
        raster = ink_box(page)
        err = max(abs(a - b) for a, b in zip(raster, tuple(vec)))
        assert err <= 0.5, (path, raster, tuple(vec), err)
        return {"file": path.rsplit("/", 1)[-1], "drawings": len(drawings), "vector_box": [round(v, 3) for v in vec],
                "raster_box": [round(v, 3) for v in raster], "max_err_pt": round(err, 3)}


def check_rotated(path):
    """Rotated/cropped export: the displayed ink box must sit inside the engine's reported display rect."""
    rect = json.load(open(path.replace(".pdf", ".json")))
    with pymupdf.open(path) as doc:
        page = doc[0]
        assert page.get_fonts() == [] and page.get_text().strip() == ""
        raster = ink_box(page)
    err = max(rect[0] - raster[0], rect[1] - raster[1], raster[2] - rect[2], raster[3] - rect[3])
    assert err <= 0.5, (path, raster, rect, err)
    return {"file": path.rsplit("/", 1)[-1], "raster_box": [round(v, 3) for v in raster], "rect": rect, "overshoot_pt": round(err, 3)}


if __name__ == "__main__":
    print(json.dumps([(check_rotated if ".rot" in p else check)(p) for p in sys.argv[1:]]))
