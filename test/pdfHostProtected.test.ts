import './stress/stubs/vscode';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { createPdfHost } from '../src/pdfHost';
import { problemPage } from '../src/pdfEditorProvider';

// Protected PDFs (owner restrictions, blank user password) open view-only through the REAL dfv-pdf worker; password-locked ones say so.
const BIN = process.env.DFV_PDF_BIN;
const PY = process.env.DFV_PDF_PYTHON || '/Users/macc/miniforge3/envs/myproject/bin/python';
const skip = !BIN || !existsSync(BIN) || !existsSync(PY) ? 'needs DFV_PDF_BIN and a Python with PyMuPDF' : false;
const uri = (fsPath: string) => ({ scheme: 'file', fsPath }) as any;

async function open(method: string, user: string, fn: (host: any, dir: string, source: string) => Promise<void>, allowed = 4) {
  const dir = mkdtempSync(join(tmpdir(), 'dfv-protected-')), ext = join(dir, 'ext'), source = join(dir, 'in.pdf');
  try {
    mkdirSync(join(ext, 'media', 'pdf', 'bin'), { recursive: true });
    symlinkSync(BIN!, join(ext, 'media', 'pdf', 'bin', 'dfv-pdf'));
    execFileSync(PY, ['-I', '-c', `import sys,pymupdf as m
d=m.open();p=d.new_page(width=300,height=200);p.insert_text((20,60),'Statement total 1234',fontsize=14)
d.save(sys.argv[1],encryption=getattr(m,sys.argv[2]),owner_pw='owner',user_pw=sys.argv[3],permissions=int(sys.argv[4]))`, source, method, user, String(allowed)]);
    const host = await createPdfHost({ extensionPath: ext, extensionUri: uri(ext), globalStorageUri: uri(join(dir, 'store')), subscriptions: [] } as any, uri(source));
    try { await fn(host, dir, source); } finally { host.dispose(); }
  } finally { rmSync(dir, { recursive: true, force: true }); }
}

for (const method of ['PDF_ENCRYPT_RC4_40', 'PDF_ENCRYPT_AES_128', 'PDF_ENCRYPT_AES_256']) {
  test(`protected PDF (${method}): readable, every change and export refused, source untouched`, { skip }, () => open(method, '', async (host, dir, source) => {
    const before = readFileSync(source), info = await host.request('get_document_info', {});
    assert.equal(info.info.encrypted, true);
    assert.equal(info.info.copy_allowed, false);
    assert.match(info.warnings[0], /view-only/);
    assert.match(JSON.stringify(await host.request('get_page_text', { page_no: 0 })), /Statement total 1234/);
    assert.ok(await host.request('render_page', { page: 0, page_no: 0, dpi: 72 }));
    const refused = (e: any) => e.reason === 'document_protected' || e.code === 'document_protected';
    await assert.rejects(host.request('page.rotate', { pages: [0], degrees: 90, layout: info.layout }), refused);
    await assert.rejects(host.request('annot.mark', { page: 0, kind: 'Highlight', rects: [[20, 40, 90, 64]], geo: info.pages[0].geo }), refused);
    await assert.rejects(host.exportTo(uri(join(dir, 'out.pdf'))), refused);
    assert.equal(existsSync(join(dir, 'out.pdf')), false);
    assert.deepEqual(readFileSync(source), before);
  }));
}
test('a PDF that needs a password says so, and the page that shows it escapes the name', { skip }, async () => {
  await assert.rejects(open('PDF_ENCRYPT_AES_256', 'secret', async () => {}), /needs a password to open/);
  const page = problemPage('<img src=x>.pdf', 'a & b');
  assert.ok(!page.includes('<img') && page.includes('&#60;img') && page.includes('a &#38; b') && !page.includes('<script'));
});
