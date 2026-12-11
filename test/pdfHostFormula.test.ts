import vscodeStub from './stress/stubs/vscode';
import assert from 'node:assert/strict';
import test from 'node:test';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createPdfHost, RELEASED_STAGES } from '../src/pdfHost';

RELEASED_STAGES.add(1); // formulas are stage P1 (R-GATE); these tests exercise them as released, behind the formula setting

// Formula edits sent exactly as media/pdf-vscode/formula.js sends them, through the extension-side host into the REAL dfv-pdf worker
// (one built from the formula engine: crates/engine/src/formula.rs), then read back with PyMuPDF from the export.
// Needs DFV_PDF_BIN (that worker) and a Python with PyMuPDF (DFV_PDF_PYTHON, default the myproject env).

const BIN = process.env.DFV_PDF_BIN;
const PY = process.env.DFV_PDF_PYTHON || '/Users/macc/miniforge3/envs/myproject/bin/python3';
const skip = !BIN || !existsSync(BIN) ? 'set DFV_PDF_BIN to the formula-capable dfv-pdf binary' : !existsSync(PY) ? 'set DFV_PDF_PYTHON to a Python with PyMuPDF' : false;
const uri = (p: string) => vscodeStub.Uri.file(p) as any;

/** One 200 x 200 page with "Body text" in 12pt Helvetica at (20, 150). */
function onePagePdf(): Buffer {
  const stream = 'BT /F1 12 Tf 20 150 Td (Body text) Tj ET';
  const objs = ['<< /Type /Catalog /Pages 2 0 R >>', '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>',
    `<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`, '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>'];
  let out = '%PDF-1.4\n';
  const offs = objs.map((o, i) => { const at = out.length; out += `${i + 1} 0 obj\n${o}\nendobj\n`; return at; });
  const x = out.length;
  out += `xref\n0 ${objs.length + 1}\n0000000000 65535 f \n${offs.map(o => `${String(o).padStart(10, '0')} 00000 n \n`).join('')}`;
  return Buffer.from(`${out}trailer\n<< /Size ${objs.length + 1} /Root 1 0 R >>\nstartxref\n${x}\n%%EOF\n`, 'latin1');
}

/** Vector path count and the text of page 0 of an exported PDF, via PyMuPDF. */
const page0 = (pdf: string): { paths: number; text: string } => JSON.parse(execFileSync(PY, ['-I', '-c',
  'import sys,json,pymupdf\np=pymupdf.open(sys.argv[1])[0]\nprint(json.dumps({"paths":len(p.get_drawings()),"text":p.get_text().strip()}))', pdf], { encoding: 'utf8' }));

async function withHost(fn: (h: Awaited<ReturnType<typeof createPdfHost>>, dir: string) => Promise<void>) {
  const dir = mkdtempSync(join(tmpdir(), 'dfv-pdf-formula-'));
  const ext = join(dir, 'ext');
  mkdirSync(join(ext, 'media', 'pdf', 'bin'), { recursive: true });
  symlinkSync(BIN!, join(ext, 'media', 'pdf', 'bin', 'dfv-pdf'));
  const source = join(dir, 'in.pdf');
  writeFileSync(source, onePagePdf());
  const context = { extensionPath: ext, extensionUri: uri(ext), globalStorageUri: uri(join(dir, 'store')), subscriptions: [] } as any;
  const host = await createPdfHost(context, uri(source), () => true);
  try { await fn(host, dir); } finally { host.dispose(); rmSync(dir, { recursive: true, force: true }); }
}

type Host = Awaited<ReturnType<typeof createPdfHost>>;
/** The body the layer sends: the viewer's doc token and revision at the time the box opened. */
const base = async (host: Host) => { const i: any = await host.request('get_document_info', {}); return { doc: i.doc, expected_revision: i.revision }; };

test('pdfHost formulas: the engine advertises the kinds and list_formulas reads through the host', { skip }, () => withHost(async host => {
  const caps: any = await host.request('get_capabilities', {});
  assert.ok(caps.edit_kinds.includes('formula.insert') && caps.edit_kinds.includes('formula.replace'));
  assert.ok(caps.methods.includes('list_formulas'));
  const none: any = await host.request('list_formulas', {});
  assert.deepEqual(none.formulas, []);
}));

test('pdfHost formulas: insert, list, replace, undo and export, in the layer shape', { skip }, () => withHost(async (host, dir) => {
  const inserted: any = await host.request('formula.insert', { ...await base(host), page: 0, x: 40, y: 100, source: String.raw`\frac{a}{b}+x^{2}`, display: false, size: 14 });
  assert.equal(inserted.revision, 1);
  assert.ok(inserted.tokens && inserted.layout && inserted.doc, 'the answer carries what the viewer needs to redraw (afterEdit)');
  const listed: any = await host.request('list_formulas', {});
  assert.equal(listed.formulas.length, 1);
  const f = listed.formulas[0];
  assert.deepEqual([f.page, f.x, f.y, f.size, f.source], [0, 40, 100, 14, String.raw`\frac{a}{b}+x^{2}`]);
  assert.equal(f.xref, inserted.formula.xref);
  // The box the layer hit-tests: bbox is relative to the baseline origin (x, y), so it spans past the origin on every side that the formula does.
  assert.ok(f.bbox[2] > 0 && f.bbox[3] > 0 && listed.revision === 1 && listed.doc === inserted.doc);

  await host.request('formula.replace', { doc: listed.doc, expected_revision: listed.revision, xref: f.xref, source: String.raw`\sqrt{x}`, display: true, size: 20 });
  const edited: any = (await host.request('list_formulas', {}));
  assert.equal(edited.formulas.length, 1);
  assert.deepEqual([edited.formulas[0].xref, edited.formulas[0].source, edited.formulas[0].display, edited.formulas[0].size], [f.xref, String.raw`\sqrt{x}`, true, 20]);

  const out = join(dir, 'out.pdf');
  await host.exportTo(uri(out));
  const shown = page0(out);
  assert.equal(shown.text, 'Body text', 'the formula is vectors: no text is added');
  assert.ok(shown.paths > 0);

  for (let i = 0; i < 2; i++) { const s: any = await host.request('get_state', {}); await host.request('undo', { change_id: s.undo_change_id, revision: s.revision }); }
  assert.deepEqual(((await host.request('list_formulas', {})) as any).formulas, []);
}));

test('pdfHost formulas: typed refusals reach the layer as answered refusals and change nothing', { skip }, () => withHost(async host => {
  const refuse = (body: object) => host.request('formula.insert', { page: 0, x: 40, y: 100, ...body }).then(() => null, (e: any) => e);
  const b = await base(host);
  for (const [source, reason] of [[String.raw`\frac{`, 'invalid_syntax'], [String.raw`\ce{H2O}`, 'unsupported_syntax'], ['x'.repeat(16 * 1024 + 1), 'source_too_large'], ['   ', 'invalid_syntax']] as const) {
    const e: any = await refuse({ ...b, source });
    assert.ok(e, `${reason}: must reject`);
    assert.equal(e.refused, true, `${reason}: an answered refusal, not a lost connection`);
    assert.equal(e.body.reason, reason, `${source.slice(0, 12)}: ${e.message}`);
    assert.ok(e.body.detail, 'the engine words are kept for the source box');
  }
  // Stale revision and unknown formula are refusals too; the document stays untouched.
  const stale: any = await refuse({ ...b, expected_revision: b.expected_revision + 5, source: 'x' });
  assert.equal(stale.status, 409);
  const gone: any = await host.request('formula.replace', { ...b, xref: 9999, source: 'x' }).then(() => null, (e: any) => e);
  assert.equal(gone.refused, true);
  assert.equal(((await host.request('get_state', {})) as any).revision, 0);
  assert.deepEqual(((await host.request('list_formulas', {})) as any).formulas, []);
}));
