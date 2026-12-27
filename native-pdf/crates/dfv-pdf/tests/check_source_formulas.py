"""Verify five source-formula replacements on a private copy. Report counts only."""
import collections
import json
from pathlib import Path
import shutil
import sys

import numpy as np
import pikepdf
import pymupdf

import check_word_exports as checks

SOURCES = ("y+1", "a=b", "z^{2}", "x_{1}", r"\alpha+\beta")
MATH_FONTS = ("PazoMath", "CMMI", "CMSY", "CMEX", "CMBSY", "MSAM", "MSBM", "MnSymbol")


def verify(source, output, page_number, xref):
    with pikepdf.open(output) as pdf:
        record = pdf.get_object(xref, 0).PieceInfo.DFV.Private.read_bytes()
        bounds = json.loads(record)["source_bounds"]
    with pymupdf.open(source) as before, pymupdf.open(output) as after:
        a, b = before[page_number], after[page_number]
        area = pymupdf.Rect(bounds) * a.transformation_matrix
        fixed = pymupdf.Rect(area.x0 - 1, area.y0 - 1, area.x1 + 1, area.y1 + 1)
        for first, second in zip(before, after, strict=True):
            if first.number != page_number and first.read_contents() != second.read_contents():
                return "other_page_changed"
        def glyphs(page):
            return collections.Counter(
                (char["c"], char["bbox"]) for block in page.get_text("rawdict")["blocks"]
                for line in block.get("lines", []) for span in line["spans"] for char in span["chars"]
                if not char["c"].isspace()
            )
        original_glyphs, remaining_glyphs = glyphs(a), glyphs(b)
        removed = original_glyphs - remaining_glyphs
        if not removed or remaining_glyphs - original_glyphs:
            return "text_replacement_changed_extractable_glyphs"
        if any(not fixed.intersects(pymupdf.Rect(box)) for _, box in removed):
            return "text_outside_source_bounds"
        area = fixed * a.rotation_matrix
    original = checks.render(source, page_number)
    updated = checks.render(output, page_number)
    if original.shape != updated.shape:
        return "page_geometry_changed"
    diff = np.any(original != updated, axis=2)
    ys, xs = np.nonzero(diff)
    scale = 2
    if not (xs.size and xs.min() >= area.x0 * scale and xs.max() <= area.x1 * scale
            and ys.min() >= area.y0 * scale and ys.max() <= area.y1 * scale):
        return "raster_diff_outside_source_bounds"
    return tuple(bounds)


def run(original):
    source = Path(checks.TMP) / "input.pdf"
    output = Path(checks.TMP) / "output.pdf"
    shutil.copyfile(original, source)
    baseline = checks.sha(source)
    counts = collections.Counter()
    good = 0
    accepted = set()
    worker, call = checks.session()
    try:
        session_id = call("open_document", params={"source_path": str(source)})["result"]["session_id"]
        doc = call("get_document_info", session_id, {})["result"]["doc"]
        with pymupdf.open(source) as pdf:
            for page in pdf:
                spans = [span for block in page.get_text("rawdict")["blocks"]
                         for line in block.get("lines", []) for span in line["spans"]
                         if span["font"].split("+")[-1].startswith(MATH_FONTS)]
                points = dict.fromkeys(
                    tuple(pymupdf.Rect(part["bbox"]) * page.rotation_matrix)
                    for span in spans for part in (span, *span["chars"])
                )
                for a, b, c, d in points:
                    revision = call("get_state", session_id, {})["result"]["revision"]
                    result = call("apply_edit", session_id, {"command": {
                        "kind": "formula.replace_pdftex", "doc": doc, "page": page.number,
                        "x": (a + c) / 2, "y": (b + d) / 2, "space": "display",
                        "source": SOURCES[good], "size": 2,
                    }}, rev=revision)
                    if "error" in result:
                        error = result["error"]
                        counts[error.get("details", {}).get("check") or error.get("reason") or error["code"]] += 1
                        continue
                    edited = result["result"]
                    output.unlink(missing_ok=True)
                    exported = call("export_verified", session_id, {"destination": str(output)}, rev=edited["revision"])
                    check = "export_failed" if "error" in exported else verify(source, output, page.number, edited["formula"]["xref"])
                    if isinstance(check, tuple):
                        key = (page.number, check)
                        if all(page.number != number or not pymupdf.Rect(check).intersects(pymupdf.Rect(prior))
                               for number, prior in accepted):
                            accepted.add(key)
                            good += 1
                    else:
                        counts[check] += 1
                    assert "error" not in call("undo", session_id, {"change_id": edited["change_id"]}, rev=edited["revision"])
                    if good == len(SOURCES):
                        break
                if good == len(SOURCES):
                    break
        assert baseline == checks.sha(source) == checks.sha(original)
        print(json.dumps({"verified": good, "required": len(SOURCES), "other_outcomes": counts}))
        return 0 if good == len(SOURCES) else 1
    finally:
        worker.stdin.close()
        worker.wait(timeout=10)


if __name__ == "__main__":
    try:
        result = run(Path(sys.argv[1]))
    finally:
        shutil.rmtree(checks.TMP)
    sys.exit(result)
