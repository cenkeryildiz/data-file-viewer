"""Independent reader for the P4 page-furniture and word-count tests (run with `python -I`).

Usage:
  check_page_marks.py inspect <pdf>
      -> JSON: per page {rect, user_unit, spans[{text,bbox,size,dir}], streams[{sha256,len}], ca[], fonts[]}.
         Text and geometry come from PyMuPDF (MuPDF); content streams, resources and alpha come from pypdf,
         so neither reader shares code with the engine under test.
  check_page_marks.py userunit <src> <dst> <factor>   (writes a copy with /UserUnit on page 1)
  check_page_marks.py words <pdf> [first last | first last x0 y0 x1 y1]
      -> JSON {"count": n}: PyMuPDF text split by the stated counting rule (pages 0-based, last exclusive;
         the optional rectangle, in top-left PDF points, keeps text spans whose centre lies inside it).
Counting rule (the word-processor convention, stated and not tuned to the engine): a word is a whitespace-delimited
token that contains at least one letter or digit. "well-known", "re-entry" and "a@b.example" are one word each, whereas
the viewer's Unicode word-boundary rule (Intl.Segmenter) splits them at the hyphen and the '@'; the tests state that
difference per fixture page instead of hiding it.
"""
import hashlib, json, math, re, sys
import pymupdf, pypdf

def tokens(text):
    return sum(any(c.isalnum() for c in t) for t in text.split())


def streams(page):
    contents = page.get("/Contents")
    if contents is None:
        return []
    contents = contents.get_object()
    items = contents if isinstance(contents, list) else [contents]
    return [it.get_object().get_data() for it in items]


def resource_keys(page, name):
    res = page.get("/Resources")
    sub = res.get_object().get(name) if res is not None else None
    return sorted(str(k) for k in sub.get_object().keys()) if sub is not None else []


def inspect(path):
    doc, rd, out = pymupdf.open(path), pypdf.PdfReader(path), []
    for i, page in enumerate(doc):
        rp = rd.pages[i]
        spans = []
        for block in page.get_text("dict")["blocks"]:
            for line in block.get("lines", []):
                for sp in line["spans"]:
                    if sp["text"].strip():
                        dx, dy = line["dir"]
                        spans.append({"text": sp["text"], "bbox": [round(v, 2) for v in sp["bbox"]], "size": round(sp["size"], 2),
                                      "angle": round(math.degrees(math.atan2(-dy, dx)), 1)})
        gs = rp["/Resources"].get("/ExtGState") if "/Resources" in rp else None
        ca = sorted({round(float(v.get_object()["/ca"]), 4) for v in gs.get_object().values() if "/ca" in v.get_object()}) if gs is not None else []
        data = streams(rp)
        out.append({"rect": [round(v, 2) for v in page.rect], "user_unit": float(rp.get("/UserUnit", 1.0)), "spans": spans,
                    "streams": [{"sha256": hashlib.sha256(d).hexdigest(), "len": len(d)} for d in data],
                    "ca": ca, "fonts": resource_keys(rp, "/Font")})
    return out


def words(path, first, last, rect=None):
    doc, n = pymupdf.open(path), 0
    for i in range(first, last):
        if rect is None:
            n += tokens(doc[i].get_text())
        else:
            # Whole lines are selected, so a span belongs to the selection when its centre lies in the rectangle.
            for sp in (s for b in doc[i].get_text("dict")["blocks"] for l in b.get("lines", []) for s in l["spans"]):
                x0, y0, x1, y1 = sp["bbox"]
                if rect[0] <= (x0 + x1) / 2 <= rect[2] and rect[1] <= (y0 + y1) / 2 <= rect[3]:
                    n += tokens(sp["text"])
    return n


def userunit(src, dst, factor):
    """A copy of `src` whose first page declares /UserUnit (a synthetic input for the refusal check)."""
    w = pypdf.PdfWriter(clone_from=src)
    w.pages[0][pypdf.generic.NameObject("/UserUnit")] = pypdf.generic.FloatObject(factor)
    w.write(dst)


if __name__ == "__main__":
    cmd, path = sys.argv[1], sys.argv[2]
    if cmd == "inspect":
        print(json.dumps(inspect(path)))
    elif cmd == "words":
        a = [float(v) for v in sys.argv[3:]]
        print(json.dumps({"count": words(path, int(a[0]), int(a[1]), a[2:6] if len(a) >= 6 else None)}))
    elif cmd == "userunit":
        userunit(path, sys.argv[3], float(sys.argv[4]))
    else:
        sys.exit("unknown command")
