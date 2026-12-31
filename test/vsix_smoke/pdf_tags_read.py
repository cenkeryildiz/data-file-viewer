"""Independent PyMuPDF readback for pdf_tags_redact.mjs: each element with the text it owns (page by page, in kid order),
whether page marks, elements and the ParentTree agree, and every place a word survives."""
import json
import re
import sys

import pymupdf

SECRET = "Zebrafish"
FORMS = [SECRET.encode(), SECRET.encode("utf-16-be"), SECRET.encode().hex().encode(), SECRET.encode("utf-16-be").hex().encode()]


TOKEN = re.compile(r"<<|>>|\[|\]|\((?:\\.|[^\\)])*\)|<[0-9A-Fa-f\s]*>|\d+ \d+ R(?![A-Za-z])|/[^\s()<>\[\]/]*|[^\s()<>\[\]/]+", re.S)


class Ref(int):
    pass


def values(source):
    """PDF syntax as Python values: dicts, lists, Ref, int; names, strings and operators stay text."""
    stack = [[]]
    for t in TOKEN.findall(source):
        if t in ("<<", "["):
            stack.append([])
            continue
        if t == ">>":
            flat = stack.pop()
            t = dict(zip(flat[::2], flat[1::2]))
        elif t == "]":
            t = stack.pop()
        elif t.endswith(" R") and t[0].isdigit():
            t = Ref(t.split()[0])
        elif re.fullmatch(r"[+-]?\d+", t):
            t = int(t)
        stack[-1].append(t)
    return stack[0]


def marks_of(page):
    """MCID -> the text its sequences draw, for the marks outside artifacts."""
    out, stack, operands = {}, [(None, False)], []
    for v in values(page.read_contents().decode("latin-1")):
        if not isinstance(v, str) or v[:1] in ("/", "(", "<"):
            operands.append(v)
            continue
        mcid, artifact = stack[-1]
        if v in ("BDC", "BMC"):
            artifact = artifact or operands[0] == "/Artifact"
            if v == "BDC" and isinstance(operands[-1], dict):
                mcid = operands[-1].get("/MCID", mcid)
            if mcid is not None and not artifact:
                out.setdefault(mcid, "")
            stack.append((mcid, artifact))
        elif v == "EMC" and len(stack) > 1:
            stack.pop()
        elif v in ("Tj", "TJ", "'", '"') and mcid is not None and not artifact:
            for s in operands[-1] if isinstance(operands[-1], list) else operands[-1:]:
                if isinstance(s, str):
                    out[mcid] += bytes.fromhex(s[1:-1]).decode("latin-1") if s[0] == "<" else s[1:-1]
        operands = []
    return out


with pymupdf.open(sys.argv[1]) as doc:
    objects = {x: doc.xref_object(x, compressed=True) for x in range(1, doc.xref_length())}
    page = doc[0]
    marks = [marks_of(p) for p in doc]
    number = {p.xref: n for n, p in enumerate(doc)}
    get = lambda v: values(objects[v])[0] if isinstance(v, Ref) else v
    listed = lambda v: [] if v is None else get(v) if isinstance(get(v), list) else [v]

    def owned(element, pg):
        """The (page, MCID) pairs among an element's own kids, in kid order."""
        for kid in listed(element.get("/K")):
            if isinstance(kid, int) and not isinstance(kid, Ref):
                yield number.get(pg), kid
            elif (d := get(kid)).get("/Type") == "/MCR" and "/Stm" not in d:
                yield number.get(d.get("/Pg", pg)), d["/MCID"]

    text_of = lambda pairs: " ".join(filter(None, (marks[p].get(n, "?") if p is not None else "?" for p, n in pairs)))
    tags = []
    for x, o in objects.items():
        role = re.search(r"/S/(\w+)", o)
        if "/StructElem" in o and role:
            element = values(o)[0]
            tags.append([role[1], text_of(owned(element, element.get("/Pg")))])

    # the tree itself: what each element owns on which pages, and whether pages and tags agree both ways
    elements, owners, parents = [], {}, {}
    root = values(objects[doc.pdf_catalog()])[0].get("/StructTreeRoot")
    tree = get(root) if root is not None else {}

    def walk(kid, pg):
        d = get(kid)
        if not isinstance(d, dict) or "/S" not in d:
            return
        pg = d.get("/Pg", pg)
        pairs = list(owned(d, pg))
        for pair in pairs:
            owners.setdefault(pair, []).append(kid)
        elements.append(dict(role=d["/S"][1:], text=text_of(pairs), pages=sorted({p for p, n in pairs if p is not None and marks[p].get(n)})))
        for k in listed(d.get("/K")):
            walk(k, pg)

    def numbers(node):
        d = get(node)
        flat = listed(d.get("/Nums"))
        parents.update(zip(flat[::2], flat[1::2]))
        for k in listed(d.get("/Kids")):
            numbers(k)

    for k in listed(tree.get("/K")):
        walk(k, None)
    if "/ParentTree" in tree:
        numbers(tree["/ParentTree"])
    present = {(p, n) for p, found in enumerate(marks) for n in found}

    def points_back(p, n):
        key = values(objects[doc[p].xref])[0].get("/StructParents")
        array = listed(parents.get(key))
        return n < len(array) and array[n] == owners[p, n][0]

    consistent = present == set(owners) and all(len(owners[m]) == 1 and points_back(*m) for m in present)
    lines = [[[round(l["spans"][0]["origin"][1], 2), "".join(s["text"] for s in l["spans"]).strip()]
              for b in p.get_text("dict")["blocks"] for l in b.get("lines", [])] for p in doc]
    held = []
    for x, o in objects.items():
        data = (doc.xref_stream(x) or b"") if doc.xref_is_stream(x) else b""
        if any(f.lower() in (o.encode("latin-1", "replace") + data).lower() for f in FORMS):
            held.append(o[:80])
    raw = open(sys.argv[1], "rb").read()
    # the rendered page and the first picture's own samples, for the fixtures that have a picture
    picture = {}
    if page.get_images():
        image = pymupdf.Pixmap(doc, page.get_images()[0][0])
        render = page.get_pixmap()
        picture = dict(render=render.samples.hex(), image=image.samples.hex(), image_size=[image.width, image.height, image.n])
    print(json.dumps([dict(text=page.get_text(), tags=sorted(tags), owned=elements, consistent=consistent, lines=lines, held=held, raw=any(f in raw for f in FORMS),
                           notes=[a.type[1] for a in page.annots()], links=len(page.get_links()),
                           structure=doc.xref_get_key(doc.pdf_catalog(), "StructTreeRoot")[0] == "xref", **picture)]))
