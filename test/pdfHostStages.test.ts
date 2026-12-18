import vscodeStub from './stress/stubs/vscode';
import assert from 'node:assert/strict';
import test from 'node:test';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createPdfHost, RELEASED_STAGES } from '../src/pdfHost';

// Stages P2-P5 (search scopes and outline, drawing comments, bookmarks, links, page marks, word-count text, privacy, recovery cleanup)
// exactly as the viewer layer in media/pdf-vscode sends them (argument shapes copied from the scripts), through the extension-side host into the
// REAL dfv-pdf worker, read back from the export with PyMuPDF. All stages are released for this file only; RELEASED_STAGES itself is untouched in shipped source.
// Needs DFV_PDF_BIN (the worker) and a Python with PyMuPDF (DFV_PDF_PYTHON, default the myproject env).

const BIN = process.env.DFV_PDF_BIN;
const PY = process.env.DFV_PDF_PYTHON || '/Users/macc/miniforge3/envs/myproject/bin/python3';
const skip = !BIN || !existsSync(BIN) ? 'set DFV_PDF_BIN to the dfv-pdf binary' : !existsSync(PY) ? 'set DFV_PDF_PYTHON to a Python with PyMuPDF' : false;
const uri = (p: string) => vscodeStub.Uri.file(p) as any;
const had = new Set(RELEASED_STAGES);
for (const n of [2, 3, 4, 5]) RELEASED_STAGES.add(n);
test.after(() => { RELEASED_STAGES.clear(); for (const n of had) RELEASED_STAGES.add(n); });

/** Three 400x400 pages: a large heading line plus body text on each. */
function pdf(): Buffer {
  const font = '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>';
  const bold = '<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >>';
  const content = (n: number) => `BT /F2 24 Tf 40 340 Td (${n} Chapter ${n}) Tj ET\nBT /F1 11 Tf 40 300 Td (Alpha beta gamma delta.) Tj 0 -14 Td (Second line of body text here.) Tj ET`;
  const objs: string[] = ['<< /Type /Catalog /Pages 2 0 R >>', '<< /Type /Pages /Kids [3 0 R 5 0 R 7 0 R] /Count 3 >>'];
  for (let i = 0; i < 3; i++) {
    const c = content(i + 1), base = objs.length + 1;
    objs.push(`<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents ${base + 1} 0 R /Resources << /Font << /F1 9 0 R /F2 10 0 R >> >> >>`,
      `<< /Length ${c.length} >>\nstream\n${c}\nendstream`);
  }
  objs.push(font, bold);
  let out = '%PDF-1.4\n';
  const offs = objs.map((o, i) => { const at = out.length; out += `${i + 1} 0 obj\n${o}\nendobj\n`; return at; });
  const x = out.length;
  out += `xref\n0 ${objs.length + 1}\n0000000000 65535 f \n${offs.map(o => `${String(o).padStart(10, '0')} 00000 n \n`).join('')}`;
  return Buffer.from(`${out}trailer\n<< /Size ${objs.length + 1} /Root 1 0 R /Info << /Title (Secret title) /Author (Secret author) >> >>\nstartxref\n${x}\n%%EOF\n`, 'latin1');
}

const py = (code: string, file: string): any => JSON.parse(execFileSync(PY, ['-I', '-c', `import sys,json,pymupdf\nd=pymupdf.open(sys.argv[1])\n${code}`, file], { encoding: 'utf8' }));

async function withHost(fn: (h: Awaited<ReturnType<typeof createPdfHost>>, dir: string, send: (op: string, body?: any) => Promise<any>) => Promise<void>) {
  const dir = mkdtempSync(join(tmpdir(), 'dfv-pdf-stages-'));
  const ext = join(dir, 'ext');
  mkdirSync(join(ext, 'media', 'pdf', 'bin'), { recursive: true });
  symlinkSync(BIN!, join(ext, 'media', 'pdf', 'bin', 'dfv-pdf'));
  const source = join(dir, 'in.pdf');
  writeFileSync(source, pdf());
  const context = { extensionPath: ext, extensionUri: uri(ext), globalStorageUri: uri(join(dir, 'store')), subscriptions: [] } as any;
  const host = await createPdfHost(context, uri(source));
  // The base every layer script builds: doc, layout and revision of the current document.
  const send = async (op: string, body: any = {}) => { try { return await send0(op, body); } catch (e: any) { if (process.env.DBG) console.log('FAILED', op, JSON.stringify(body)); throw e; } };
  const send0 = async (op: string, body: any = {}) => {
    const info: any = await host.request('get_document_info', {});
    return host.request(op, { doc: info.doc, ...(op.startsWith('annot.') ? {} : { layout: info.layout }), expected_revision: info.revision, ...body });
  };
  try { await fn(host, dir, send); } finally { host.dispose(); rmSync(dir, { recursive: true, force: true }); }
}
const geo = async (h: any, page = 0) => ((await h.request('get_document_info', {})) as any).pages[page].geo as string;
const refused = (p: Promise<any>, reason?: string) => assert.rejects(p, (e: any) => e.refused === true && (!reason || e.reason === reason || e.body?.reason === reason));
const out = async (h: any, dir: string, name: string) => { const p = join(dir, name); await h.exportTo(uri(p)); return p; };

test('stages: capabilities advertise P3-P5 kinds and the search scopes the viewer offers', { skip }, () => withHost(async host => {
  const caps: any = await host.request('get_capabilities', {});
  for (const kind of ['annot.draw', 'annot.move', 'annot.resize', 'annot.style', 'annot.reply', 'annot.review', 'bookmark.add', 'bookmark.promote', 'link.add', 'link.set', 'link.delete',
    'page.header_footer', 'page.remove_header_footer', 'page.watermark', 'page.remove_watermark', 'privacy.metadata', 'privacy.remove_hidden'])
    assert.ok(caps.edit_kinds.includes(kind), kind);
  // The viewer's search panel reads capabilities.search; the worker nests it under engine.search and the host hoists it.
  assert.deepEqual(caps.search.scopes, ['text', 'comments', 'headings']);
  assert.ok(caps.search.case_sensitive && caps.search.whole_word);
}));

test('stages P2: search scopes (text, comments, whole word, case) and the heading analysis', { skip }, () => withHost(async (host, _dir, send) => {
  const run = async (params: any) => {
    const job: any = await host.request('start_search', { expected_revision: ((await host.request('get_state', {})) as any).revision, case_sensitive: false, whole_word: false, scope: 'text', ...params });
    for (let i = 0; i < 100; i++) {
      const r: any = await host.request('read_search', { search_id: job.search_id, cursor: 0, limit: 100 });
      if (r.state !== 'running') return r;
      await new Promise(res => setTimeout(res, 50));
    }
    throw new Error('search did not finish');
  };
  assert.equal((await run({ query: 'alpha' })).matches.length, 3);
  assert.equal((await run({ query: 'alpha', case_sensitive: true })).matches.length, 0);
  assert.equal((await run({ query: 'alph', whole_word: true })).matches.length, 0);
  assert.equal((await run({ query: 'needle', scope: 'comments' })).matches.length, 0);
  const info: any = await host.request('get_document_info', {});
  await host.request('annot.note', { page: 0, doc: info.doc, geo: await geo(host), selection_kind: 'text', rects: [[40, 88, 130, 104]], contents: 'a needle in the comment', expected_revision: info.revision });
  const found = await run({ query: 'needle', scope: 'comments' });
  assert.equal(found.matches.length, 1);
  assert.equal(found.matches[0].scope, 'comments');
  const headings = await run({ query: 'Chapter', scope: 'headings', whole_word: true });
  assert.equal(headings.state, 'complete');
  assert.deepEqual(headings.matches.map((match: any) => [match.page, match.scope]), [[0, 'headings'], [1, 'headings'], [2, 'headings']]);
  assert.equal((await run({ query: 'alpha', scope: 'headings' })).matches.length, 0);
  await refused(host.request('start_search', { query: 'x', scope: 'formula_source', expected_revision: ((await host.request('get_state', {})) as any).revision }));
  // Heading analysis exactly as the bookmark manager starts and reads it.
  const state: any = await host.request('get_state', {});
  const start: any = await host.request('start_outline_analysis', { expected_revision: state.revision });
  let answer: any;
  for (let i = 0; i < 100; i++) {
    answer = await host.request('read_outline_analysis', { analysis_id: start.analysis_id, cursor: 0, limit: 200 });
    if (answer.status !== 'running') break;
    await new Promise(res => setTimeout(res, 50));
  }
  assert.equal(answer.status, 'complete');
  assert.deepEqual([answer.pages_scanned, answer.pages_total, answer.revision === state.revision], [3, 3, true]);
  assert.deepEqual(answer.items.map((i: any) => [i.title, i.dest.page, i.level]).sort(), [['1 Chapter 1', 0, 1], ['2 Chapter 2', 1, 1], ['3 Chapter 3', 2, 1]]);
  assert.ok(answer.items.every((i: any) => ['likely', 'uncertain', 'certain'].includes(i.confidence) || typeof i.confidence === 'string'));
  void send;
}));

test('stages P3: drawing comments as the layer sends them reach the export and are reviewable', { skip }, () => withHost(async (host, dir, send) => {
  const g = await geo(host);
  const color = [0x26 / 255, 0x70 / 255, 0xc9 / 255];
  const base = { page: 0, geo: g, contents: '', font_size: 12, color, opacity: 1, width: 1 };
  await send('annot.draw', { ...base, shape: 'box', rect: [20, 30, 100, 80] });
  await send('annot.draw', { ...base, shape: 'arrow', from: [20, 200], to: [100, 240] });
  await send('annot.draw', { ...base, shape: 'ink', strokes: [[[10, 10], [30, 40], [60, 20]]] });
  await send('annot.draw', { ...base, shape: 'text', contents: 'Plain ASCII text', rect: [150, 30, 300, 90], fill: color });
  await send('annot.draw', { ...base, shape: 'stamp', stamp: 'Draft', rect: [150, 120, 300, 180] });
  await refused(send('annot.draw', { ...base, shape: 'text', contents: 'Türkçe İ', rect: [150, 200, 300, 260] }));
  const listed: any = await host.request('list_annotations', { pages: [0] });
  const box = listed.annots.find((a: any) => a.kind === 'Square');
  assert.ok(box && box.xref > 0 && box.edit_rect.length === 4);
  await send('annot.move', { xref: box.xref, delta: [10, 5] });
  await send('annot.resize', { xref: box.xref, rect: [30, 35, 120, 95] });
  await send('annot.style', { xref: box.xref, color: [1, 0, 0], opacity: 0.5, width: 2 });
  await send('annot.reply', { xref: box.xref, contents: 'a reply' });
  await send('annot.review', { xref: box.xref, state: 'Accepted' });
  const exported = await out(host, dir, 'drawn.pdf');
  const kinds = py('print(json.dumps(sorted(a.type[1] for p in d for a in p.annots())))', exported);
  for (const k of ['Square', 'Line', 'Ink', 'FreeText', 'Stamp']) assert.ok(kinds.includes(k), k);
  assert.ok(kinds.includes('Text'), 'the reply is a Text annotation');
}));

test('stages P3: bookmarks (add, rename, target, move, open, delete, promote) and links (add, set, delete) read back from the export', { skip }, () => withHost(async (host, dir, send) => {
  const nav = async () => (await host.request('get_navigation', {})) as any;
  assert.deepEqual((await nav()).outline ?? [], []);
  await send('bookmark.add', { title: 'First', page: 0, parent: [] });
  await send('bookmark.add', { title: 'Second', page: 1, parent: [] });
  await send('bookmark.add', { title: 'Child İ', page: 2, parent: [0] });
  let tree = (await nav()).outline;
  assert.deepEqual(tree.map((i: any) => [i.title, i.path]), [['First', [0]], ['Child İ', [0, 0]], ['Second', [1]]]);
  await send('bookmark.rename', { path: [1], title: 'Second renamed' });
  await send('bookmark.target', { path: [1], page: 2 });
  await send('bookmark.move', { path: [0, 0], parent: [1], index: 0 });
  await send('bookmark.open', { path: [0], open: true });
  tree = (await nav()).outline;
  assert.deepEqual(tree.map((i: any) => i.title), ['First', 'Second renamed', 'Child İ']);
  await send('bookmark.promote', { title: 'Detected headings', entries: [{ title: '1 Chapter 1', level: 1, page: 0 }, { title: 'Sub', level: 2, page: 1 }] });
  assert.ok((await nav()).outline.some((i: any) => i.title === '1 Chapter 1'));
  const before = await out(host, dir, 'bm.pdf');
  assert.ok(py('print(json.dumps(d.get_toc()))', before).some((e: any) => e[1] === 'Second renamed'));
  await send('bookmark.delete', { path: (await nav()).outline.find((i: any) => i.title === 'Second renamed').path });
  assert.ok(!(await nav()).outline.some((i: any) => i.title === 'Second renamed' || i.title === 'Child İ'));
  await refused(send('bookmark.rename', { path: [99], title: 'x' }));

  const links = async () => (await host.request('get_page_links', { page: 0 })) as any;
  assert.deepEqual((await links()).links, []);
  await send('link.add', { page: 0, rect: [30, 30, 180, 60], destination: { kind: 'page', page: 2 } });
  await send('link.add', { page: 0, rect: [30, 80, 180, 110], destination: { kind: 'uri', uri: 'https://example.com/a' }, style: { visible: true, color: [0, 0, 1], width: 1, dashed: false, underline: true, highlight: 'invert' } });
  let page = await links();
  assert.equal(page.links.length, 2);
  assert.ok(page.layout && !page.truncated);
  const web = page.links.find((l: any) => l.dest?.kind === 'uri');
  assert.equal(web.dest.uri, 'https://example.com/a');
  await send('link.set', { page: 0, xref: web.xref, destination: { kind: 'uri', uri: 'mailto:a@example.com' }, rect: [30, 80, 200, 120] });
  page = await links();
  assert.equal(page.links.find((l: any) => l.xref === web.xref).dest.uri, 'mailto:a@example.com');
  for (const bad of ['javascript:alert(1)', 'https://user:pw@example.com/', 'http://exa mple.com', 'file:///etc/passwd'])
    await refused(send('link.add', { page: 0, rect: [30, 130, 180, 150], destination: { kind: 'uri', uri: bad } }));
  const exported = await out(host, dir, 'links.pdf');
  const exportedLinks = py('print(json.dumps([[l["kind"], l.get("uri",""), l.get("page",-1)] for l in d[0].get_links()]))', exported);
  assert.deepEqual(exportedLinks.sort(), [[1, '', 2], [2, 'mailto:a@example.com', -1]].sort());
  await send('link.delete', { page: 0, xref: web.xref });
  assert.equal((await links()).links.length, 1);
  assert.equal(py('print(json.dumps(len(d[0].get_links())))', await out(host, dir, 'links2.pdf')), 1);
  // Links are never followed by the host: no op executes a destination.
  await refused(host.request('open_link', { uri: 'https://example.com' }));
}));

test('stages P4: header/footer and watermark apply, replace and remove; word-count text is readable per page', { skip }, () => withHost(async (host, dir, send) => {
  const textOf = (file: string, i: number): string => py(`print(json.dumps(d[${i}].get_text()))`, file);
  const color = [0.5, 0.5, 0.5];
  await send('page.header_footer', { pages: [0, 1, 2], font_size: 10, color, text: ['Left', '', '', '', '<<Page 1 of n>>', ''], start_number: 1 });
  let file = await out(host, dir, 'hf.pdf');
  assert.match(textOf(file, 0), /Page 1 of 3/);
  assert.match(textOf(file, 2), /Page 3 of 3/);
  await send('page.header_footer', { pages: [0, 1, 2], font_size: 10, color, text: ['', '', '', '', 'Replaced', ''], start_number: 1 });
  file = await out(host, dir, 'hf2.pdf');
  assert.match(textOf(file, 1), /Replaced/);
  assert.doesNotMatch(textOf(file, 1), /Page 2 of 3/);
  await send('page.remove_header_footer', { pages: [0, 1, 2] });
  file = await out(host, dir, 'hf3.pdf');
  assert.doesNotMatch(textOf(file, 1), /Replaced/);
  assert.match(textOf(file, 1), /Alpha beta gamma/);
  await send('page.watermark', { pages: [0, 1], font_size: 0, color, text: 'DRAFT', opacity: 0.25, rotation: 45 });
  file = await out(host, dir, 'wm.pdf');
  assert.match(textOf(file, 0), /DRAFT/);
  assert.doesNotMatch(textOf(file, 2), /DRAFT/);
  await send('page.remove_watermark', { pages: [0, 1] });
  assert.doesNotMatch(textOf(await out(host, dir, 'wm2.pdf'), 0), /DRAFT/);
  // Unsupported characters and out-of-range pages refuse; nothing changes.
  await refused(send('page.watermark', { pages: [0], font_size: 0, color, text: 'Taslak ŞĞİ', opacity: 0.25, rotation: 45 }));
  await refused(send('page.header_footer', { pages: [7], font_size: 10, color, text: ['x', '', '', '', '', ''], start_number: 1 }));
  assert.doesNotMatch(textOf(await out(host, dir, 'wm3.pdf'), 0), /Taslak/);
  // The word counter reads get_page_lines per page, and needs geo/truncated/lines[].chars[].c.
  const lines: any = await host.request('get_page_lines', { page: 0 });
  assert.equal(lines.geo, await geo(host));
  assert.ok(!lines.truncated);
  const text = lines.lines.map((l: any) => l.chars.map((c: any) => c.c).join('')).join('\n');
  assert.equal(new Intl.Segmenter('und', { granularity: 'word' }).segment(text)[Symbol.iterator]().next().done, false);
  assert.equal([...new Intl.Segmenter('und', { granularity: 'word' }).segment(text)].filter(p => p.isWordLike).length, 3 + 4 + 6); // "1 Chapter 1", "Alpha beta gamma delta.", "Second line of body text here."
}));

test('stages P5: metadata, hidden-information removal and redaction gating; recovery cleanup lists only the host-vetted inventory', { skip }, () => withHost(async (host, dir, send) => {
  await send('privacy.metadata', { fields: { Title: 'Public', Author: '', Subject: '', Keywords: '', Creator: '', Producer: '' } });
  let file = await out(host, dir, 'meta.pdf');
  const meta = py('print(json.dumps(d.metadata))', file);
  assert.equal(meta.title, 'Public');
  assert.ok(!meta.author);
  const result: any = await send('privacy.remove_hidden', { categories: ['metadata', 'comments'] });
  assert.ok(result.privacy_report?.removed, 'the report the dialog prints');
  file = await out(host, dir, 'hidden.pdf');
  assert.ok(!py('print(json.dumps(d.metadata))', file).title);
  await refused(send('privacy.remove_hidden', { categories: ['nonsense'] }));
  await refused(send('privacy.remove_hidden', { categories: [] }));
  const listed: any = await host.request('list_obsolete_recoveries', {});
  assert.ok(Array.isArray(listed.recoveries));
  await refused(host.request('discard_obsolete_recoveries', { recoveries: [{ backup_id: 'forged', created: 1, bytes: 1, fingerprint: 'x' }] }), 'recovery_changed');
}));
