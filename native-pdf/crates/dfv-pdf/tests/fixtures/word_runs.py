"""word_runs.pdf: rows drawn as several touching text objects, as Word exports them.
usage: python word_runs.py REGULAR ITALIC OUT.pdf   (TeX Gyre Termes, GUST Font License)"""
import sys
import pymupdf

SIZE, LEAD, LEFT, RIGHT = 11, 14, 72, 372
A = ("Banks settle payments with each other every day and the central bank watches the total closely because a "
     "small shortage in one place can spread quickly through the system when nobody is willing to lend overnight.")
B = ("A second paragraph follows with its own indent so the rewriting of the first one must stop before it reaches "
     "this text and leave every letter here exactly where it was drawn.")
C = ("Underlined words cannot move because the line below them is a separate drawing that would stay behind when "
     "the sentence changes its length.")
doc = pymupdf.open()
page = doc.new_page(width=444, height=420)
faces = [pymupdf.Font(fontfile=f) for f in sys.argv[1:3]]
names = ["R", "I"]
for name, file in zip(names, sys.argv[1:3]):
    page.insert_font(fontname=name, fontfile=file)
width = lambda t, f=0: faces[f].text_length(t, SIZE)
ops, y = [], 360


def show(x, y, text, f, tc=0):
    codes = "".join("%04x" % faces[f].has_glyph(ord(c)) for c in text)
    ops.append(f"BT /{names[f]} {SIZE} Tf {tc} Tc 1 0 0 1 {x:.4f} {y} Tm <{codes}> Tj ET")
    return x + width(text, f) + tc * len(text)


def paragraph(text, indent=0, italic=(), justify=True, underline=None):
    global y
    rows, row, words = [], [], text.split()
    for w in words:
        room = RIGHT - LEFT - (indent if not rows else 0)
        if row and width(" ".join(row + [w])) > room:
            rows.append(row)
            row = []
        row.append(w)
    rows.append(row)
    for n, row in enumerate(rows):
        x = LEFT + (indent if n == 0 else 0)
        free = RIGHT - x - sum(width(w, w in italic) for w in row)
        gap = free / (len(row) - 1) if justify and n + 1 < len(rows) else width(" ")
        for i, w in enumerate(row):
            f, start = int(w in italic), x
            # Two touching pieces for each longer word, each in its own text object.
            # Word attaches the space to the word and varies the letter spacing a little from word to word.
            tc = 0.002 * (i % 3 - 1)
            for piece in ([w] if len(w) < 5 else [w[:3], w[3:]]):
                x = show(x, y, piece, f, tc)
            show(x, y, " ", f, tc)
            if w == underline:
                ops.append(f"{start:.4f} {y - 1.5} {x - start:.4f} 0.6 re f")
            x += gap
        y -= LEAD


paragraph(A, italic=("central", "bank"))
paragraph(B, indent=18)
y -= 12
paragraph(C, underline="separate")
xref = doc.get_new_xref()
doc.update_object(xref, "<<>>")
doc.update_stream(xref, "\n".join(ops).encode(), new=True)
page.set_contents(xref)
doc.subset_fonts()
doc.set_metadata({})
doc.save(sys.argv[3], garbage=4, deflate=True, no_new_id=True)
