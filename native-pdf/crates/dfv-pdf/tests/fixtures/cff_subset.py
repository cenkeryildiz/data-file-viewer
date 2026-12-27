"""Generate a synthetic simple WinAnsi PDF with a licensed local CFF subset.

Usage: python cff_subset.py /path/to/texgyrepagella-regular.otf cff_subset.pdf
"""
import io
import sys
from pathlib import Path
from fontTools import subset
from fontTools.ttLib import TTFont

source, destination = map(Path, sys.argv[1:])
font = TTFont(source)
name = font['name'].getDebugName(6)
assert name == 'TeXGyrePagella-Regular'
text = 'Alpha test'
units = font['head'].unitsPerEm
widths = {ord(c): round(font['hmtx'][font.getBestCmap()[ord(c)]][0] * 1000 / units, 2) for c in set(text)}
options = subset.Options()
options.notdef_outline = True
subsetter = subset.Subsetter(options=options)
subsetter.populate(text=text)
subsetter.subset(font)
raw = io.BytesIO()
font.save(raw)
subset_font = TTFont(io.BytesIO(raw.getvalue()))
cff = subset_font.getTableData('CFF ')
charset = '/' + '/'.join(n for n in subset_font.getGlyphOrder() if n != '.notdef')
widths_pdf = ' '.join(str(widths.get(code, 0)) for code in range(32, 127))
base = 'ABCDEF+' + name
cmap = b'/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /Adobe-Identity-UCS def /CMapType 2 def 1 begincodespacerange <00> <FF> endcodespacerange 1 beginbfrange <20> <7E> <0020> endbfrange endcmap CMapName currentdict /CMap defineresource pop end end'

def stream(data, attrs=''):
    return f'<< /Length {len(data)} {attrs} >>\nstream\n'.encode() + data + b'\nendstream'

objects = [
    b'<< /Type /Catalog /Pages 2 0 R >>',
    b'<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    b'<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 500] /Resources << /Font << /F1 4 0 R >> >> /Contents 8 0 R >>',
    f'<< /Type /Font /Subtype /Type1 /BaseFont /{base} /Encoding /WinAnsiEncoding /FirstChar 32 /LastChar 126 /Widths [{widths_pdf}] /FontDescriptor 5 0 R /ToUnicode 7 0 R >>'.encode(),
    f'<< /Type /FontDescriptor /FontName /{base} /Flags 32 /FontBBox [-200 -300 1200 1000] /ItalicAngle 0 /Ascent 750 /Descent -250 /CapHeight 700 /StemV 80 /CharSet ({charset}) /FontFile3 6 0 R >>'.encode(),
    stream(cff, '/Subtype /Type1C'),
    stream(cmap),
    stream(f'BT /F1 14 Tf 50 400 Td ({text}) Tj ET'.encode()),
]
output = bytearray(b'%PDF-1.4\n%\xe2\xe3\xcf\xd3\n')
offsets = [0]
for i, obj in enumerate(objects, 1):
    offsets.append(len(output))
    output.extend(f'{i} 0 obj\n'.encode() + obj + b'\nendobj\n')
xref = len(output)
output.extend(f'xref\n0 {len(offsets)}\n0000000000 65535 f \n'.encode())
for offset in offsets[1:]:
    output.extend(f'{offset:010d} 00000 n \n'.encode())
output.extend(f'trailer\n<< /Size {len(offsets)} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n'.encode())
destination.write_bytes(output)
