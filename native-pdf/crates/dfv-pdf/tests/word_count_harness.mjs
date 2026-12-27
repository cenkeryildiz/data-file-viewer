// Runs the viewer's real word-count.js (media/pdf-vscode/word-count.js) against the real worker, with a minimal DOM stub.
// Usage: node word_count_harness.mjs <worker> <word-count.js> <pdf> <scenario-json>
// Scenario: {scope, first, last, selection, after:{requests:N, do:"stop"|"revision"|"edit", page, doc_edit}}.
// Prints {result, requests, stopped} as JSON. S.revision/S.doc.pages[].geo mirror what the viewer holds after open_document.
import { spawn } from 'node:child_process';
import { readFileSync, mkdtempSync, mkdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
const [, , workerPath, scriptPath, pdf, scenarioJson] = process.argv;
const sc = JSON.parse(scenarioJson);
const tmp = mkdtempSync(join(tmpdir(), 'dfv-wc-')); mkdirSync(join(tmp, 'rec'));
const child = spawn(workerPath, ['--stdio'], { env: { PATH: '/nonexistent', TMPDIR: tmp, DFV_PDF_RECOVERY_ROOT: join(tmp, 'rec'), HOME: tmp }, cwd: tmp, stdio: ['pipe', 'pipe', 'ignore'] });
let next = 0, buf = ''; const waiting = new Map();
child.stdout.on('data', d => { buf += d; let i; while ((i = buf.indexOf('\n')) >= 0) { const line = buf.slice(0, i); buf = buf.slice(i + 1); const v = JSON.parse(line); if (!v.event) waiting.get(v.request_id)?.(v); } });
const call = (method, session, params = {}, rev) => new Promise(res => { const id = ++next; waiting.set(id, res);
  child.stdin.write(JSON.stringify({ protocol_version: 1, request_id: id, method, params, ...(session && { session_id: session }), ...(rev !== undefined && { expected_revision: rev }) }) + '\n'); });

class El { constructor(tag) { this.tag = tag; this.value = ''; this.disabled = false; this.hidden = false; this.textContent = ''; this.children = new Map(); }
  setAttribute() {} append() {} addEventListener() {} showModal() {} close() {}
  querySelector(sel) { if (!this.children.has(sel)) this.children.set(sel, new El('field')); return this.children.get(sel); } }
const made = []; const parking = new El('div');
globalThis.document = { createElement: tag => { const e = new El(tag); made.push(e); return e; }, getElementById: () => parking, body: new El('body') };
const opened = await call('open_document', null, { source_path: pdf }); const session = opened.result.session_id;
globalThis.S = { doc: { doc: opened.result.document_id, pages: opened.result.pages.map(p => ({ geo: p.geo })) }, revision: opened.result.revision };
if (sc.selection) { globalThis.SEL = { range: [0, sc.selection.length], chars: [...sc.selection].map(c => ({ c })) }; globalThis.selectionText = (chars, r) => chars.slice(r[0], r[1]).map(c => c.c).join(''); }
globalThis.PDFUI = { addTool() {} };
let requests = 0, fired = false, stopped = false;
globalThis.dfvRequest = async (method, params) => {
  const answer = (await call(method, session, { page_no: params.page })).result; requests++;
  if (sc.after && !fired && requests >= sc.after.requests) { fired = true;
    if (sc.after.do === 'stop') { stopped = true; dialog.querySelector('#wc-stop').onclick(); }
    else if (sc.after.do === 'revision') S.revision++;
    else if (sc.after.do === 'edit') { // an edit the viewer has not yet picked up: only the engine's page token tells.
      const st = (await call('get_state', session)).result;
      const r = await call('apply_edit', session, { command: { kind: 'page.watermark', pages: [sc.after.page], text: 'DRAFT', doc: st.document_id, layout: st.layout } }, st.revision);
      if (r.error) throw Error(JSON.stringify(r.error)); } }
  return answer; };
(0, eval)(readFileSync(scriptPath, 'utf8'));
const button = made.find(e => e.tag === 'button'), dialog = made.find(e => e.tag === 'dialog'); const f = id => dialog.querySelector('#wc-' + id);
button.onclick(); f('scope').value = sc.scope; if (sc.first) f('first').value = String(sc.first); if (sc.last) f('last').value = String(sc.last);
await f('run').onclick();
console.log(JSON.stringify({ result: f('result').textContent, requests, stopped }));
child.kill(); process.exit(0);
