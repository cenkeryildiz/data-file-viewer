#!/usr/bin/env node
// WEB-01: pdf_creator option 4 (pdf_web.py) in headless Chrome, on the viewer and worker of a VSIX.
// Usage: node test/vsix_smoke/pdf_web.mjs path-to.vsix   Env: DFV_REF_PYTHON (fastapi, uvicorn, pymupdf), DFV_PDF_CREATOR.
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { createHash } from 'node:crypto';
import { spawn, execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { vsixManifest } from './helpers.mjs';

const { chromium } = createRequire(import.meta.url)('playwright');
const vsix = path.resolve(process.argv[2] ?? process.env.DFV_VSIX);
const py = process.env.DFV_REF_PYTHON ?? 'python3';
const creator = process.env.DFV_PDF_CREATOR ?? path.join(os.homedir(), 'Desktop/Kod/Projects/Python/pdf_creator');
const sha = async f => createHash('sha256').update(await fs.readFile(f)).digest('hex');
const root = await fs.mkdtemp(path.join(os.tmpdir(), 'dfvweb-'));
let host, browser, failed = 0, log = '';
const step = async (name, fn) => {
  try { const note = await fn(); console.log(`PASS ${name}${note ? ` - ${note}` : ''}`); }
  catch (e) { failed++; console.log(`FAIL ${name} - ${String(e.message).split('\n').slice(0, 3).join(' ')}`); }
};
try {
  const version = vsixManifest(vsix).version;
  execFileSync('unzip', ['-q', vsix, 'extension/*', '-d', root]);
  await fs.mkdir(path.join(root, 'exts'));
  await fs.rename(path.join(root, 'extension'), path.join(root, 'exts', `cenker-local.data-file-viewer-${version}`));
  const src = path.join(root, 'web.pdf'), out = path.join(root, 'edited_web.pdf');
  execFileSync(py, ['-c', `
import pymupdf as fitz, sys
d = fitz.open(); p = d.new_page(width=400, height=500)
p.insert_text((40, 60), "Plain words to style", fontsize=14)
x = fitz.Pixmap(fitz.csRGB, fitz.IRect(0, 0, 8, 4)); x.set_rect(x.irect, (200, 30, 30))
p.insert_image(fitz.Rect(40, 200, 120, 240), pixmap=x); d.save(sys.argv[1])`, src]);
  const original = await sha(src);
  host = spawn(py, ['-u', '-c', `
import sys; sys.path[:0] = [sys.argv[1], sys.argv[1] + "/pdf_parts"]
import Config_PDF as cfg
cfg.EXTENSIONS_DIR, cfg.WEB_PORT, cfg.WEB_OPEN_BROWSER, cfg.WEB_FORMULA_EDITING = sys.argv[2], 0, False, True
from pdf_parts import pdf_web
pdf_web.serve(sys.argv[3])`, creator, path.join(root, 'exts'), src], { env: { ...process.env, PYTHONDONTWRITEBYTECODE: '1' } });
  const exited = new Promise(r => host.once('exit', r));
  const url = await new Promise((ok, no) => {
    const see = c => { log += c; const m = log.match(/http:\/\/127\.0\.0\.1:\d+\/\?k=\S+/); if (m) ok(m[0]); };
    host.stdout.on('data', see); host.stderr.on('data', see);
    exited.then(() => no(new Error(`host stopped: ${log.slice(-600)}`))); setTimeout(() => no(new Error(`no address: ${log.slice(-600)}`)), 60000).unref();
  });
  browser = await chromium.launch({ channel: 'chrome', headless: true });
  const page = await browser.newPage();
  const errors = []; page.on('pageerror', e => errors.push(e.message));
  await page.goto(url);
  await page.waitForFunction(() => typeof S !== 'undefined' && S.doc?.pages?.length === 1 && document.querySelector('#pages .page img')?.naturalWidth > 0, null, { timeout: 60000 });
  // Sends one request as the viewer does and returns the answer, or {refused: reason}.
  const rpc = (op, params = {}) => page.evaluate(([op, params]) => dfvRequest(op, params).catch(e => ({ refused: e?.reason ?? e?.body?.reason ?? e?.code ?? String(e?.message), message: e?.message })), [op, params]);
  const edit = async (op, params) => {
    const s = await rpc('get_state'), r = await rpc(op, { expected_revision: s.revision, ...params });
    assert.ok(!r.refused, `${op}: ${r.refused}: ${r.message}`);
    assert.equal((await rpc('get_state')).revision, s.revision + 1, `${op} made no revision`);
    return r;
  };
  const geo = async () => (await rpc('get_document_info')).pages[0].geo;

  await step('the viewer opens without the token in its address or script errors', async () => {
    assert.ok(!page.url().includes('k='), page.url()); assert.deepEqual(errors, []);
  });
  await step('a removed tool is refused, as in the extension', async () => {
    const before = (await rpc('get_state')).revision;
    const r = await rpc('apply_edit', { expected_revision: before, command: { kind: 'page.watermark', text: 'x' } });
    assert.equal(r.refused, 'tool_not_released'); assert.ok((await rpc('link.add')).refused);
    const caps = await rpc('get_capabilities');
    assert.deepEqual(caps.edit_kinds.filter(k => /^(link|bookmark)\.|header_footer|watermark/.test(k)), []);
    assert.ok(caps.edit_kinds.includes('object.edit'));
    assert.equal((await rpc('get_state')).revision, before);
  });
  await step('typography: a line turns red', async () => {
    await edit('text.style', { page: 0, geo: await geo(), rects: [[38, 44, 200, 66]], color: [1, 0, 0] });
  });
  await step('object: a picture moves', async () => {
    await edit('object.edit', { page: 0, geo: await geo(), action: 'transform', point: [80, 220], rect: [140, 260, 220, 300] });
  });
  await step('form: a field is made and filled', async () => {
    let f = await rpc('list_form_fields');
    const made = await edit('form.create', { page: 0, box: [40, 340, 200, 362], type: 'text', doc: f.doc, layout: f.layout });
    f = await rpc('list_form_fields');
    await edit('form.fill', { name: made.name ?? f.fields[0].name, values: ['Filled in'], doc: f.doc, layout: f.layout });
  });
  await step('formula: one is inserted, undone and redone', async () => {
    await edit('formula.insert', { doc: (await rpc('get_document_info')).doc, page: 0, x: 60, y: 420, source: '\\frac{a}{b}', display: false, size: 14 });
    const count = async () => (await rpc('list_formulas')).formulas.length;
    assert.equal(await count(), 1);
    for (const [op, n] of [['undo', 0], ['redo', 1]]) {
      const s = await rpc('get_state'), r = await rpc(op, { revision: s.revision, change_id: s[`${op}_change_id`] }); assert.ok(!r.refused, `${op}: ${r.refused}`);
      assert.equal(await count(), n);
    }
  });
  await step('export: the copy holds every edit and the original is unchanged', async () => {
    const r = await rpc('export_verified', { compact: true }); assert.ok(!r.refused, r.refused);
    execFileSync('qpdf', ['--check', out], { stdio: 'pipe' });
    const seen = JSON.parse(execFileSync(py, ['-c', `
import pymupdf as fitz, json, sys
p = fitz.open(sys.argv[1])[0]
print(json.dumps({"red": [s["text"] for b in p.get_text("dict")["blocks"] for l in b.get("lines", []) for s in l["spans"] if s["color"] == 0xff0000],
  "image": [[round(v) for v in i["bbox"]] for i in p.get_image_info()], "field": [w.field_value for w in p.widgets()]}))`, out]).toString());
    assert.match(seen.red.join(''), /Plain words to style/);
    assert.deepEqual(seen.image, [[140, 260, 220, 300]]); assert.deepEqual(seen.field, ['Filled in']);
    assert.equal(await sha(src), original);
  });
  await step('Ctrl+C stops the host and its worker', async () => {
    await browser.close(); browser = undefined; host.kill('SIGINT');
    const late = Symbol(); let t;
    assert.notEqual(await Promise.race([exited, new Promise(r => { t = setTimeout(r, 20000, late); })]), late, 'still running after 20 s'); clearTimeout(t);
    assert.ok(!execFileSync('ps', ['-axo', 'command=']).toString().includes(root), 'a process of this run is left');
  });
} catch (e) { failed++; console.log(`FAIL setup - ${e.message}`); }
finally {
  await browser?.close().catch(() => {});
  if (host && host.exitCode === null && host.signalCode === null) host.kill('SIGTERM');
  if (failed) console.log(log.slice(-1500));
  await fs.rm(root, { recursive: true, force: true, maxRetries: 5 });
}
process.exit(failed ? 1 : 0);
