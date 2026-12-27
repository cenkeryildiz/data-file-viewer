"""Independent readback for the three exported pdftex_paragraph regression cycles.

Run with Conda myproject: python check_paragraph_exports.py <source.pdf> <DFV_EVIDENCE_COPY>
PyMuPDF is an independent reader; it is never a shipped extension dependency.
"""
import json
import sys
from pathlib import Path

import numpy as np
import pymupdf


def raster(page):
    pix = page.get_pixmap(dpi=144)
    return np.frombuffer(pix.samples, np.uint8).reshape(pix.h, pix.w, pix.n)


source, exports = Path(sys.argv[1]), Path(sys.argv[2])
footer = "A second short line stays untouched."
with pymupdf.open(source) as original:
    original_footer = [w[:5] for w in original[0].get_text("words") if w[1] > 200]
    previous = original[0].read_contents()
    for index in range(3):
        with (
            pymupdf.open(exports / f"paragraph-{index}.pdf") as edited,
            pymupdf.open(exports / f"paragraph-{index}-undo.pdf") as undone,
            pymupdf.open(exports / f"paragraph-{index}-redo.pdf") as redone,
        ):
            key = edited.xref_get_key(edited[0].xref, "PDFStudioNativeParagraphs")[1]
            record = json.loads(edited.xref_stream(int(key.split()[0])))["blocks"][0]
            assert " ".join(edited[0].get_text().replace(footer, "").split()) == " ".join(record["source"].split())
            assert [w[:5] for w in edited[0].get_text("words") if w[1] > 200] == original_footer
            body = lambda page: [line for block in page.get_text("dict")["blocks"] for line in block.get("lines", []) if line["bbox"][1] < 200]
            lines = body(edited[0])
            boxes = [line["bbox"] for line in body(original[0]) + lines]
            region = [min(b[0] for b in boxes), min(b[1] for b in boxes), max(b[2] for b in boxes), max(b[3] for b in boxes)]
            changed = np.any(raster(original[0]) != raster(edited[0]), axis=2)
            x0, y0, x1, y1 = region
            changed[max(0, int(y0 * 2) - 2):int(y1 * 2) + 3, max(0, int(x0 * 2) - 2):int(x1 * 2) + 3] = False
            assert not changed.any(), "pixels changed outside the paragraph"
            assert all(line["bbox"][0] >= 49 and line["bbox"][2] <= 370 for line in lines), "column overflow"
            ordered = sorted(lines, key=lambda line: line["bbox"][1])
            assert all(a["bbox"][3] <= b["bbox"][1] + 0.01 for a, b in zip(ordered, ordered[1:])), "row overlap"
            assert undone[0].read_contents() == previous, "undo content differs"
            assert redone[0].read_contents() == edited[0].read_contents(), "redo content differs"
            previous = edited[0].read_contents()
            print(f"cycle {index}: exact text, {len(lines)} rows, unchanged footer/outside pixels, exact undo/redo")
