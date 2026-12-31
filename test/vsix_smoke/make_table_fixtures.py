import sys, sqlite3, os
import pandas as pd, pyarrow as pa, pyarrow.ipc as ipc, pyarrow.parquet as pq, duckdb
d = sys.argv[1]; os.makedirs(d, exist_ok=True)
n = int(os.environ.get('DFV_FIXTURE_ROWS', 3))  # tables.mjs asks for enough rows to have a last page
df = pd.DataFrame({'id': range(1, n + 1), 'name': ['alpha', 'beta', 'gamma', *[f'row {i}' for i in range(4, n)], *['omega'] * (n > 3)],
                   'score': [10.5, 20.25, 30.0, *[i + 0.25 for i in range(4, n + 1)]]})
t = pa.Table.from_pandas(df)
pq.write_table(t, f'{d}/sample.parquet')
df.to_excel(f'{d}/sample.xlsx', index=False)
with ipc.new_file(f'{d}/sample.arrow', t.schema) as w: w.write_table(t)
with ipc.new_stream(f'{d}/sample.arrows', t.schema) as w: w.write_table(t)
import pyarrow.feather as ft; ft.write_feather(t, f'{d}/sample.feather', compression='uncompressed')  # the viewer cannot read compressed Feather
df.to_stata(f'{d}/sample.dta', write_index=False, version=118)  # pandas' default (114) is not readable by DuckDB read_dta
for n in ('sample.sqlite', 'sample.db'):
    p = f'{d}/{n}'
    if os.path.exists(p): os.remove(p)
    c = sqlite3.connect(p); df.to_sql('items', c, index=False); c.commit(); c.close()
p = f'{d}/sample.duckdb'
if os.path.exists(p): os.remove(p)
c = duckdb.connect(); c.register('df', df)  # pin the storage format: a newer duckdb defaults to files the bundled engine (64-68) rejects
c.execute(f"attach '{p}' as o (storage_version 'v1.4.0')"); c.execute('create table o.items as select * from df'); c.close()

# B3 workbook formats, built record by record like native/crates/table/tests/workbook_imports.rs (no Office needed).
import base64, hashlib, struct, zipfile
ROWS = [('id', 'name', 'score'), *df.itertuples(index=False, name=None)]
p = lambda fmt, *v: struct.pack('<' + fmt, *v)

def make_zip(path, parts):
    with zipfile.ZipFile(path, 'w', zipfile.ZIP_DEFLATED) as z:
        for name, data in parts: z.writestr(name, data)

def make_ods(path):
    cell = lambda v: (f'<table:table-cell office:value-type="string"><text:p>{v}</text:p></table:table-cell>' if isinstance(v, str)
                      else f'<table:table-cell office:value-type="float" office:value="{v}"><text:p>{v}</text:p></table:table-cell>')
    rows = ''.join(f'<table:table-row>{"".join(map(cell, r))}</table:table-row>' for r in ROWS)
    make_zip(path, [('mimetype', 'application/vnd.oasis.opendocument.spreadsheet'), ('META-INF/manifest.xml',
        '<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/></manifest:manifest>'),
        ('content.xml', f'<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet><table:table table:name="Data">{rows}</table:table></office:spreadsheet></office:body></office:document-content>')])

def make_xlsb(path):
    def rec(i, data=b''):
        out = bytes([i]) if i < 128 else bytes([(i & 127) | 128, i >> 7]); n = len(data)
        while True:
            b, n = n & 127, n >> 7; out += bytes([b | (128 if n else 0)])
            if not n: return out + data
    wide = lambda s: p('I', len(s)) + s.encode('utf-16-le')
    body = b''
    for r, row in enumerate(ROWS):
        body += rec(0, p('I', r) + bytes(13))
        for c, v in enumerate(row): body += rec(6, p('II', c, 0) + wide(v)) if isinstance(v, str) else rec(5, p('IId', c, 0, v))
    rel = lambda kind, target: f'<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="one" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/{kind}" Target="{target}"/></Relationships>'
    make_zip(path, [('[Content_Types].xml', '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/workbook.bin" ContentType="application/vnd.ms-excel.sheet.binary.macroEnabled.main"/><Override PartName="/sheet.bin" ContentType="application/vnd.ms-excel.worksheet"/></Types>'),
        ('_rels/.rels', rel('officeDocument', 'workbook.bin')), ('_rels/workbook.bin.rels', rel('worksheet', 'sheet.bin')),
        ('workbook.bin', rec(131) + rec(143) + rec(156, p('II', 0, 1) + wide('one') + wide('Data')) + rec(144) + rec(132)),
        ('sheet.bin', rec(129) + rec(145) + body + rec(146) + rec(130))])

def compound_file(streams):
    """Version 3 compound file: small streams in the mini stream, larger ones in 512-byte sectors."""
    FREE, END = 0xFFFFFFFF, 0xFFFFFFFE; up = lambda n, s: -(-n // s)
    mini, minifat, starts = b'', [], []
    for _, d in streams:
        if len(d) >= 4096: starts.append(None); continue
        first, n = len(minifat), up(len(d), 64); starts.append(first)
        minifat += [first + k + 1 for k in range(n - 1)] + [END]; mini += d.ljust(n * 64, b'\0')
    blobs = [bytes(up(len(streams) + 1, 4) * 512), b''.join(p('I', v) for v in minifat), mini] + [d for _, d in streams if len(d) >= 4096]
    counts = [up(len(b), 512) for b in blobs]; nfat = 1
    while nfat * 128 < nfat + sum(counts): nfat += 1
    fat, at, pos = [0xFFFFFFFD] * nfat, [], nfat
    for n in counts:
        at.append(pos if n else END); fat += [pos + k + 1 for k in range(n - 1)] + [END] * bool(n); pos += n
    fat += [FREE] * (nfat * 128 - len(fat)); big = iter(at[3:]); dirs = b''
    def entry(name, kind, start, size, right=FREE, child=FREE):
        u = name.encode('utf-16-le'); return u.ljust(64, b'\0') + p('HBBIII', len(u) + 2, kind, 1, FREE, right, child) + bytes(36) + p('IQ', start, size)
    dirs += entry('Root Entry', 5, at[2], len(mini), child=1)
    for k, ((name, d), s) in enumerate(zip(streams, starts)):
        dirs += entry(name, 2, next(big) if s is None else s, len(d), right=k + 2 if k + 1 < len(streams) else FREE)
    blobs[0] = dirs.ljust(len(blobs[0]), b'\0')
    head = bytes.fromhex('D0CF11E0A1B11AE1') + bytes(16) + p('HHHHH', 0x3E, 3, 0xFFFE, 9, 6) + bytes(10) + p('IIIIIIII', nfat, at[0], 0, 4096, at[1], counts[1], END, 0)
    head += b''.join(p('I', i if i < nfat else FREE) for i in range(109))
    return head + b''.join(p('I', v) for v in fat) + b''.join(b.ljust(up(len(b), 512) * 512, b'\0') for b in blobs)

def make_xls(path):
    rec = lambda i, d=b'': p('HH', i, len(d)) + d
    bof = lambda kind: rec(0x809, p('HHHHII', 0x600, kind, 0x0DBB, 0x07CC, 0, 6))
    glob = lambda off: bof(5) + rec(0x85, p('IBBBB', off, 0, 0, 4, 0) + b'Data') + rec(0x0A)
    body = b''
    for r, row in enumerate(ROWS):
        for c, v in enumerate(row):
            body += rec(0x204, p('HHHHB', r, c, 0, len(v), 0) + v.encode('latin1')) if isinstance(v, str) else rec(0x203, p('HHHd', r, c, 0, v))
    stream = glob(len(glob(0))) + bof(0x10) + rec(0x200, p('IIHHH', 0, len(ROWS), 0, 3, 0)) + body + rec(0x0A)
    open(path, 'wb').write(compound_file([('Workbook', stream)]))

def encrypt_agile(plain, password):
    """Office Agile encryption (AES-256-CBC, SHA-512, spin 100,000), without the dataIntegrity element."""
    from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
    sha = lambda *parts: hashlib.sha512(b''.join(parts)).digest()
    def cbc(key, iv, data):
        e = Cipher(algorithms.AES(key), modes.CBC(iv)).encryptor(); return e.update(data.ljust(-(-len(data) // 16) * 16, b'\0')) + e.finalize()
    salt, data_salt, secret, verifier = (os.urandom(n) for n in (16, 16, 32, 16))
    h = sha(salt, password.encode('utf-16-le'))
    for i in range(100000): h = sha(p('I', i), h)
    b64 = lambda b: base64.b64encode(b).decode()
    field = lambda block, data: b64(cbc(sha(h, bytes.fromhex(block))[:32], salt, data))
    par = lambda s: f'saltSize="16" blockSize="16" keyBits="256" hashSize="64" cipherAlgorithm="AES" cipherChaining="ChainingModeCBC" hashAlgorithm="SHA512" saltValue="{b64(s)}"'
    xml = ('<?xml version="1.0" encoding="UTF-8" standalone="yes"?>\r\n<encryption xmlns="http://schemas.microsoft.com/office/2006/encryption" xmlns:p="http://schemas.microsoft.com/office/2006/keyEncryptor/password">'
        f'<keyData {par(data_salt)}/><keyEncryptors><keyEncryptor uri="http://schemas.microsoft.com/office/2006/keyEncryptor/password"><p:encryptedKey spinCount="100000" {par(salt)} '
        f'encryptedVerifierHashInput="{field("FEA7D2763B4B9E79", verifier)}" encryptedVerifierHashValue="{field("D7AA0F6D3061344E", sha(verifier))}" encryptedKeyValue="{field("146E0BE7ABACD0D6", secret)}"/></keyEncryptor></keyEncryptors></encryption>')
    body = b''.join(cbc(secret, sha(data_salt, p('I', i // 4096))[:16], plain[i:i + 4096]) for i in range(0, len(plain), 4096))
    return compound_file([('EncryptionInfo', p('HHI', 4, 4, 0x40) + xml.encode()), ('EncryptedPackage', p('Q', len(plain)) + body)])

make_ods(f'{d}/sample.ods'); make_xlsb(f'{d}/sample.xlsb'); make_xls(f'{d}/sample.xls')

if len(sys.argv) > 2:  # phase1.mjs: sys.argv[2] is the synthetic password of locked.xlsx
    import xlsxwriter
    plain = open(f'{d}/sample.xlsx', 'rb').read()
    open(f'{d}/locked.xlsx', 'wb').write(encrypt_agile(plain, sys.argv[2]))
    wb = xlsxwriter.Workbook(f'{d}/book.xlsx'); ws = wb.add_worksheet('Data')
    for r, row in enumerate(ROWS): ws.write_row(r, 0, row)
    ws.add_table('A1:C4', {'name': 'ScoresTbl', 'columns': [{'header': h} for h in ROWS[0]]})
    ws.write_formula('E2', '=SUM(C2:C4)+Other!A1', None, 160.75)
    ws.write_row('G2', ['left', 7]); ws.write_row('G3', ['right', 8]); wb.define_name('Picked', '=Data!$G$2:$H$3')
    ws.data_validation('C2:C4', {'validate': 'decimal', 'criteria': 'between', 'minimum': 0, 'maximum': 50})
    wb.add_worksheet('Other').write('A1', 100); lock = wb.add_worksheet('Locked'); lock.write_row('A1', ['key', 'value']); lock.write_row('A2', ['k', 1]); lock.protect(); wb.close()
    c = duckdb.connect()
    c.execute(f"copy (select i as id, i * 2 as twice from range(120005) r(i)) to '{d}/big.csv' (header)")
    c.execute(f"copy (select i as t, case when i = 654321 then 9999.0 else sin(i / 5000.0) end as v from range(1000000) r(i)) to '{d}/million.parquet' (format parquet)")
    c.execute(f"copy (select i as id, i * 0.5 as price, 'row ' || i as note from range(1500000) r(i)) to '{d}/bigsave.csv' (header)")
    open(f'{d}/latex.csv', 'w', encoding='utf-8').write('id,label,amount\n1,50% & $x_1$ #a {b} ~c ^d \\e,10.5\n2,İstanbul ığüşöç,\n3,plain,-3\n')
    open(f'{d}/calc.csv', 'w').write('id,price,qty\n1,2.5,4\n2,3,5\n3,,6\n')
    calc = pd.DataFrame({'id': [1, 2, 3], 'price': [2.5, 3.0, None], 'qty': [4, 5, 6]}); ct = pa.Table.from_pandas(calc, preserve_index=False)
    pq.write_table(ct, f'{d}/calc.parquet'); ft.write_feather(ct, f'{d}/calc.feather', compression='uncompressed')
    for n, new in (('calc.arrow', ipc.new_file), ('calc.arrows', ipc.new_stream)):
        with new(f'{d}/{n}', ct.schema) as w: w.write_table(ct)
    # DR-14: values that a rewrite can silently coerce; row 2 is the one edited.
    from decimal import Decimal as D
    nan, inf = float('nan'), float('inf')
    typed = pa.table({'id': pa.array([1, 2, 3], pa.int64()), 'name': ['alpha', 'beta', 'gamma'],
        'whole': pa.array([-0.0, 2.0, 3.0], pa.float64()), 'special': pa.array([inf, nan, -inf], pa.float64()),
        'single': pa.array([1.5, 2.0, None], pa.float32()),
        'dec': pa.array([D('-0.000001'), D('99999999999999999999999999999999.123456'), None], pa.decimal128(38, 6)),
        'big': pa.array([-2**63, 2**53 + 1, 2**63 - 1], pa.int64()), 'ubig': pa.array([0, 2**64 - 1, None], pa.uint64()),
        'empty': pa.array([1, None, 3], pa.int32()), 'day': pa.array([0, None, 20000], pa.date32())})
    pq.write_table(typed, f'{d}/typed.parquet'); ft.write_feather(typed, f'{d}/typed.feather', compression='uncompressed')
    for n, new in (('typed.arrow', ipc.new_file), ('typed.arrows', ipc.new_stream)):
        with new(f'{d}/{n}', typed.schema) as w: w.write_table(typed)
    # DR-15: dates, a formula, a validation rule and a hidden sheet.
    from datetime import date
    wb = xlsxwriter.Workbook(f'{d}/dated.xlsx'); ws = wb.add_worksheet('Data'); day = wb.add_format({'num_format': 'yyyy-mm-dd'})
    ws.add_table('A1:C4', {'name': 'DatesTbl', 'columns': [{'header': h} for h in ('id', 'name', 'when')]})
    for r, (n, when) in enumerate((('alpha', date(2026, 1, 15)), ('beta', date(2026, 2, 28)), ('gamma', date(2026, 3, 31))), 1):
        ws.write_number(r, 0, r); ws.write_string(r, 1, n); ws.write_datetime(r, 2, when, day)
    ws.write_formula('E2', '=SUM(A2:A4)+Hidden!A1', None, 106)
    ws.data_validation('A2:A4', {'validate': 'decimal', 'criteria': 'between', 'minimum': 0, 'maximum': 50})
    hidden = wb.add_worksheet('Hidden'); hidden.write('A1', 100); hidden.write_formula('B1', '=A1*2', None, 200); hidden.hide(); wb.close()
    # DR-16: the reference values are repeated in r_readback.R.
    ref = pa.table({'id': pa.array([1, 2, 3], pa.int32()), 'name': ['alpha', 'beta', 'gamma'],
        'day': pa.array([date(2026, 1, 15), None, date(2026, 3, 31)], pa.date32()), 'score': pa.array([10.5, 20.25, None], pa.float64())})
    pq.write_table(ref, f'{d}/r.parquet')
    c = duckdb.connect(); c.register('ref', ref); c.execute(f"attach '{d}/r.duckdb' as o (storage_version 'v1.4.0')")
    c.execute('create table o.items as select * from ref'); c.close()
