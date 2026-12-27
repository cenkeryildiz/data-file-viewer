import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import { createHash } from 'node:crypto';
import path from 'node:path';
import net from 'node:net';
import { fileURLToPath } from 'node:url';
import { spawn, execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { codeCli, vscodeExecutable, vsixManifest } from './helpers.mjs';

const { chromium } = createRequire(import.meta.url)('playwright');
const args = process.argv.slice(2);
const opt = n => { const i = args.indexOf(n); return i < 0 ? undefined : args[i + 1]; };
const here = p => fileURLToPath(new URL(p, import.meta.url));
const candidate = args.find((a, i) => !a.startsWith('--') && !['--shots', '--only'].includes(args[i - 1]));
assert.ok(candidate, 'Pass the exact candidate VSIX path');
const vsix = path.resolve(candidate);
const timeout = +(process.env.DFV_SMOKE_TIMEOUT_MS || 60000);
const python = process.env.DFV_PYTHON || '/Users/macc/miniforge3/envs/myproject/bin/python3';
const sleep = ms => new Promise(r => setTimeout(r, ms));
const sha = async f => createHash('sha256').update(await fs.readFile(f)).digest('hex');
const readJson = (script, f) => JSON.parse(execFileSync(python, ['-I', here(script), f], { stdio: ['ignore', 'pipe', 'pipe'], maxBuffer: 1 << 26 }).toString());
export const near = (a, b, tol, what) => assert.ok(Math.abs(a - b) <= tol, `${what}: ${a} is not within ${tol} of ${b}`);
export const norm = s => s.replace(/\s+/g, ' ').trim();
/** A refusal code that says nothing: the engine's default, a protocol or transport failure, or none at all. */
export const generic = c => !c || /^(edit_refused|internal_error|protocol_error|invalid_request|unavailable|no_document|refused|internal|http_\d+|stale_\w+)$/i.test(c);

const PW = 400, PH = 300; // the hand-written fixtures, in points


export async function packagedSmoke(groups, generator, reader, exercise) {
  const only = (opt('--only') ?? groups.join(',')).toUpperCase().split(',').map(s => s.trim());
  assert.ok(only.length && only.every(g => groups.includes(g)), 'Unknown smoke group');
  const results = [];
  const read = f => readJson(reader, f);
  const manifest = vsixManifest(vsix);
  const extId = `${manifest.publisher}.${manifest.name}`;
  const root = await fs.mkdtemp('/tmp/dfvp-');
  const shots = opt('--shots') ? path.resolve(opt('--shots')) : path.join(root, 'shots');
  await fs.mkdir(shots, { recursive: true });
  const user = path.join(root, 'user'), exts = path.join(root, 'extensions'), ws = path.join(root, 'ws'), fx = path.join(root, 'fixtures');
  await fs.mkdir(path.join(user, 'User'), { recursive: true }); await fs.mkdir(ws); await fs.mkdir(fx);
  await fs.writeFile(path.join(user, 'User', 'settings.json'), JSON.stringify({
    'workbench.startupEditor': 'none', 'security.workspace.trust.enabled': false, 'extensions.autoUpdate': false,
    'extensions.ignoreRecommendations': true, 'update.mode': 'none', 'telemetry.telemetryLevel': 'off',
    'files.simpleDialog.enable': true, 'window.dialogStyle': 'custom', 'window.confirmBeforeClose': 'never', 'files.hotExit': 'off',
    'workbench.editorAssociations': { '*.pdf': 'dataFileViewer.pdf' },
    'chat.disableAIFeatures': true, 'workbench.secondarySideBar.defaultVisibility': 'hidden', 'workbench.layoutControl.enabled': false, // room for the whole Edit toolbar
  }));
  const profileArgs = ['--user-data-dir', user, '--extensions-dir', exts];
  const env = { ...process.env }; delete env.ELECTRON_RUN_AS_NODE;
  let child, browser;
  const stop = () => { if (child?.pid) try { process.kill(-child.pid, 'SIGKILL'); } catch {} try { execFileSync('pkill', ['-9', '-f', root]); } catch {} };
  const deadline = setTimeout(() => { stop(); console.error('pdf_parity exceeded its deadline.'); process.exit(1); }, 25 * 60000);
  try {
    execFileSync(python, ['-I', here(generator), fx], { stdio: 'pipe' });
    execFileSync(codeCli(), [...profileArgs, '--install-extension', vsix, '--force'], { stdio: 'pipe', timeout: 90000 });
    console.log(`profile ${root}\nvsix ${path.basename(vsix)} (${extId}@${manifest.version}); groups ${only.join(',')}`);
    const probe = net.createServer(); await new Promise(r => probe.listen(0, '127.0.0.1', r));
    const port = probe.address().port; await new Promise(r => probe.close(r));
    child = spawn(vscodeExecutable(), [...profileArgs, `--remote-debugging-port=${port}`, '--disable-gpu', '--disable-workspace-trust',
      // a window covered by another test window would stop drawing, and nothing in it could be clicked
      '--disable-backgrounding-occluded-windows', '--disable-renderer-backgrounding', '--disable-background-timer-throttling',
      '--disable-extension', 'GitHub.copilot-chat', '--skip-welcome', '--skip-release-notes', '--disable-telemetry', '--new-window', ws],
    { env, detached: true, stdio: 'ignore' });
    for (let i = 0; i < 120 && !browser; i++) { try { browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 1000 }); } catch { await sleep(250); } }
    assert.ok(browser, 'VS Code debugging endpoint');
    const page = () => browser.contexts()[0]?.pages().at(-1);
    const waitFor = async (what, fn, ms = timeout) => { for (const end = Date.now() + ms; Date.now() < end;) { const v = await fn().catch(() => undefined); if (v) return v; await sleep(200); } throw new Error(`timed out: ${what}`); };
    const until = (what, fn, ms) => waitFor(what, async () => (await fn()) || undefined, ms);
    await waitFor('workbench', async () => page()?.locator('.monaco-workbench').count());
    await sleep(2000);
    if (await page().locator('.part.sidebar').isVisible()) await page().keyboard.press('Meta+b'); // the editor gets the width

    // ---- harness state: the frame of the document under test ----
    let F, current, fresh = false; // fresh: an editor was opened and nothing was typed in it yet
    const $ = s => F.locator(s);
    const rev = () => F.evaluate(() => S.revision);
    const snap = () => F.evaluate(() => ({ revision: S.revision, edits: document.getElementById('editinfo').textContent, toast: document.getElementById('toast').textContent.trim(), draft: S.draft && { refusal: S.draft.refusal?.code, message: S.draft.refusal?.message?.slice(0, 160) }, status: document.querySelector('#editor .ipstatus')?.textContent, errs: window.__errs?.slice(-3) })).catch(e => ({ unreadable: String(e.message).slice(0, 200) }));
    const shot = async name => { const p = path.join(shots, `${name}.png`); await page().screenshot({ path: p }).catch(() => {}); return p; };

    const record = (name, status, note = '') => { results.push({ name, status }); console.log(`${status.padEnd(4)} ${name}${note ? ' - ' + note : ''}`); };
    const run = async (name, fn) => {
      try { record(name, 'PASS', (await fn()) ?? ''); }
      catch (e) {
        const status = e.notAutomatable ? 'N/A' : 'FAIL';
        results.push({ name, status });
        console.log(`${status.padEnd(4)} ${name} - ${String(e.message).split('\n').slice(0, 16).join(' | ')}${e.notAutomatable ? '' : `\n     state ${JSON.stringify(await snap())}\n     screenshot ${await shot(name.replace(/\W+/g, '_'))}`}`);
      }
    };
    const answerModal = async button => {
      const dialog = page().locator('.monaco-dialog-box');
      await until('host modal dialog', async () => (await dialog.count()) > 0, 10000);
      const msg = (await dialog.innerText()).replace(/\s+/g, ' ');
      await dialog.getByRole('button', { name: button }).click();
      return msg;
    };
    /** Open fixture `file` as ws/<name>; the copy's SHA-256 is kept for the "original unchanged" checks. */
    const openDoc = async (file, name = file) => {
      const dst = path.join(ws, name); await fs.copyFile(path.resolve(fx, file), dst); // an absolute `file` reopens an export
      const hash = await sha(dst);
      execFileSync(codeCli(), [...profileArgs, '-r', dst], { stdio: 'pipe', timeout: 30000 });
      F = await waitFor(`webview of ${name}`, async () => {
        for (const f of page().frames().filter(f => f.url().includes('vscode-webview')))
          if (await f.evaluate(n => typeof S !== 'undefined' && S.doc?.name === n && !!document.querySelector('#page-0 img, #page-0 canvas'), name)) return f;
      });
      // every refused request is kept with its stable code (reason, else engineCode, else code), for the refusals no draft shows
      await F.evaluate(() => { window.__errs = []; window.addEventListener('message', ({ data }) => { if (data?.type === 'res' && data.error) { const j = JSON.stringify(data.error); window.__errs.push({ msg: String(data.error?.message ?? j).slice(0, 240), code: (j.match(/"reason":"(\w+)"/) || j.match(/"engineCode":"(\w+)"/) || j.match(/"code":"(\w+)"/) || [])[1] }); } }); });
      current = { name, dst, hash, original: path.resolve(fx, file) };
      return current;
    };
    const closeDoc = async () => { // each document is closed unsaved; its worker goes with it
      const name = current?.name; if (!name) return;
      try {
        await page().locator('.tab').filter({ hasText: name }).first().click();
        await page().keyboard.press('Meta+w');
        const dialog = page().locator('.monaco-dialog-box');
        await until(`${name} closed`, async () => { // the question comes late on a busy Mac
          if (await dialog.count()) await dialog.getByRole('button', { name: "Don't Save" }).click({ timeout: 2000 }).catch(() => {});
          return !(await page().locator('.tab').filter({ hasText: name }).count());
        }, 12000);
      } finally {
        assert.equal(await sha(current.dst), current.hash, 'the opened original changed');
        assert.equal(await sha(current.original), current.hash, 'the source fixture changed');
      }
    };
    const tab = n => $(`[data-workspace-tab="${n}"]`).click();
    const edited = async fn => { const before = await rev(); await fn(); await until('document revision grows', async () => (await rev()) > before, 30000).catch(async e => { throw Error(`${e.message} ${JSON.stringify(await snap())}`); }); await sleep(500); };
    const clickTool = async sel => { if (!(await $(sel).first().isVisible())) await $('#tools-more').click(); await $(sel).first().click(); };
    const pageReady = async () => { await $('#page-0').scrollIntoViewIfNeeded(); await until('page image', () => F.evaluate(() => { const i = document.querySelector('#page-0 img'); return !i || (i.complete && i.naturalWidth); })); };
    /** Absolute screen point of (x, y) points from the page's top-left corner (the 400x300 fixtures). */
    const at = async (x, y, i = 0) => { const b = await $(`#page-${i}`).boundingBox(); return [b.x + x * b.width / PW, b.y + y * b.height / PH]; };
    const dbl = async (x, y) => { await pageReady(); const [a, b] = await at(x, y); await page().mouse.dblclick(a, b); };
    const drag = async (from, to, steps = 6) => { const m = page().mouse; await m.move(...from); await m.down(); await m.move(...to, { steps }); await m.up(); };
    /** Export a copy through the Export button and its simple file dialog; returns the copy's path. */
    const exportTo = async (out, confirm) => {
      const file = path.join(ws, out);
      await $('#export').click();
      if (confirm) await answerModal(confirm); // an open, unapplied draft is announced before the export
      const box = page().locator('.quick-input-widget input.input').first();
      await waitFor('save dialog', async () => (await box.count()) && await box.isVisible());
      await box.fill(file); await page().keyboard.press('Enter');
      await waitFor(`exported ${out}`, async () => (await fs.stat(file).catch(() => null))?.size > 0);
      await sleep(800);
      assert.equal(await sha(current.dst), current.hash, 'the opened file changed on disk (export must write only the new file)');
      return file;
    };
    const selectWord = async (x, y) => { await dbl(x, y); await until('word selected', () => F.evaluate(() => !!SEL.range)); };
    /** Drag across the first line of latin.pdf (every character is 6 pt wide at 12 pt; "beta" is 11 pt after the first step). */
    const selectLine = async () => {
      await pageReady();
      const a = await at(21, 35), b = await at(145, 35);
      await drag(a, b);
      await until('line selected', () => F.evaluate(() => !!SEL.range && SEL.range[1] > SEL.range[0] + 10));
      await until('style controls live', async () => !(await $('#stylegroup [data-style="bold"]').first().isDisabled()), 15000);
    };
    const group = name => only.includes(name);

    // ---- text editing in the editor the user sees: click a run, retype in place (or in the line panel), Apply ----
    const toastText = () => $('#toast').innerText().catch(() => '').then(t => t.trim());
    /** Click the run whose text contains `key` (or let the function `key` click) in Edit; returns 'inplace' | 'panel', or {refused} when no editor opened. */
    const openAt = async key => {
      await tab('edit'); await pageReady();
      await until('run boxes', () => $('.tspan').count());
      const errs = await F.evaluate(() => window.__errs.length);
      await (typeof key === 'function' ? key() : $(`.tspan[title*="${key}"]`).first().click());
      const seen = await waitFor('editor or refusal', async () => (await $('#editor').count()) ? 'editor' : (await F.evaluate(n => window.__errs[n] ?? null, errs)) ? 'refused' : /No editable text/.test(await toastText()) ? 'none' : undefined, 20000);
      if (seen === 'editor') fresh = true;
      if (seen === 'editor') return (await $('#editor .iptext').count()) ? 'inplace' : 'panel';
      const e = await F.evaluate(n => window.__errs[n] ?? null, errs);
      return { refused: { code: e?.code, message: e?.msg ?? await toastText() } };
    };
    const draftAnswer = () => F.evaluate(() => S.draft?.refusal ? { code: S.draft.refusal.code, message: S.draft.refusal.message } : null);
    /** Retype in the open editor: `transform(textShown)` is the new text. Returns {orig, refusal} (in place) or {orig} (panel, no preview). */
    const typeIn = async transform => {
      if (await $('#editor .iptext').count()) {
        await until('first preview', () => F.evaluate(() => (S.draft?.token && S.draft.readyGen === S.draft.gen) || S.draft?.refusal), 20000);
        if (fresh) assert.equal(await F.evaluate(() => draftDirty(S.draft) && S.draft.text()), false, 'text was in the editor before the test typed');
        fresh = false;
        const orig = await $('#editor .iptext').innerText(), next = transform(orig);
        assert.notEqual(next, orig, `the edit changes nothing in ${JSON.stringify(orig)}`);
        await $('#editor .iptext').fill(next);
        await until('typed text reaches the draft', () => F.evaluate(t => S.draft?.gen > 0 && S.draft.text() === t, next), 15000);
        await until('answer for the new text', () => F.evaluate(() => (S.draft?.refusal && S.draft.answered === S.draft.gen && !S.draft.pending) || (S.draft?.token && S.draft.readyGen === S.draft.gen)), 20000);
        return { orig, refusal: await draftAnswer() };
      }
      const orig = await $('#espan').inputValue(), next = transform(orig);
      assert.notEqual(next, orig, `the edit changes nothing in ${JSON.stringify(orig)}`);
      await $('#espan').fill(next);
      return { orig, refusal: null };
    };
    /** Apply what was typed; {kind:'accepted'} once the revision grows, else {kind:'refused', code, message} from the request that failed. */
    const commit = async () => {
      const before = await rev(), errs = await F.evaluate(() => window.__errs.length);
      await ((await $('#editor .iptext').count()) ? $('#ipsave') : $('#ereplace')).click();
      const r = await until('the edit lands or is refused', () => F.evaluate(([b, n]) => S.revision > b ? 'ok' : window.__errs.length > n ? 'refused' : null, [before, errs]), 30000);
      if (r === 'ok') { await sleep(500); return { kind: 'accepted' }; }
      const e = await F.evaluate(n => window.__errs[n], errs);
      return { kind: 'refused', code: e.code, message: e.msg };
    };
    /** Open the run, retype, Apply: {kind:'accepted'} or {kind:'refused', code, message, at:'open'|'draft'|'apply'}. */
    const tryEdit = async (key, transform, inspect) => {
      const opened = await openAt(key);
      if (opened.refused) return { kind: 'refused', at: 'open', ...opened.refused };
      await inspect?.();
      const typed = await typeIn(transform);
      if (typed.refusal) return { kind: 'refused', at: 'draft', ...typed.refusal };
      const done = await commit();
      return done.kind === 'refused' ? { ...done, at: 'apply' } : done;
    };
    const assertEdited = (r, what) => assert.equal(r.kind, 'accepted', `${what} was refused: ${r.code} (${r.at}) ${r.message}`);

    /** A function for openAt: click page `i` at (x, y) points from its top-left corner (the 400x300 fixtures). */
    const point = (x, y, i = 0) => async () => {
      await $(`#page-${i}`).scrollIntoViewIfNeeded();
      const b = await $(`#page-${i}`).boundingBox();
      await $(`#page-${i}`).click({ position: { x: x * b.width / PW, y: y * b.height / PH }, timeout: 10000 });
    };
    /** The draft's answer to its current text after the consents allowed: null when Apply is ready, else the refusal code. */
    const settle = async ({ room = true, next = false } = {}) => {
      for (let step = 0; step < 5; step++) {
        const d = await until('draft answer', () => F.evaluate(() => { const d = S.draft; return d && !d.pending && d.answered === d.gen && (d.refusal || (d.token && d.readyGen === d.gen)) && { gen: d.gen, code: d.refusal?.code ?? null }; }), 30000);
        if (!d.code) return null;
        const grow = $('#ipgrowbox');
        if (await grow.isVisible() && !(await grow.isChecked())) await grow.check();
        else if (room && await $('#ipmovebelow').isVisible()) await $('#ipmovebelow').click();
        else if (next && await $('#ipnextpage').isVisible()) await $('#ipnextpage').click();
        else return d.code;
        await until('the consent reaches the draft', () => F.evaluate(g => S.draft?.gen > g, d.gen), 10000);
      }
      throw new Error('the draft kept asking for consent');
    };
    /** "Edit this line only": the line panel, reached from the paragraph editor through a paragraph_ refusal. */
    const linePanel = async key => {
      const how = await openAt(key);
      assert.ok(!how.refused, `the editor did not open: ${JSON.stringify(how.refused)}`);
      if (how === 'panel') return;
      await typeIn(t => t + ' and more words'.repeat(12));
      const code = await settle({ room: false });
      assert.match(String(code), /^paragraph_/, 'the fixture no longer offers "Edit this line only"');
      await $('#ipline').click();
      await until('line panel or discard prompt', async () => (await $('#editor-transition-discard').isVisible()) || (await $('#espan').count()), 10000);
      if (await $('#editor-transition-discard').isVisible()) await $('#editor-transition-discard').click();
      await until('line panel', () => $('#espan').count(), 15000);
    };
    /** The engine's document is byte for byte `original` (Export may write a smaller copy, so its bytes say nothing). */
    const digest = async () => (await F.evaluate(() => dfvRequest('get_document_info', {}))).verified_digest;
    /** `original` is a file, or an earlier `digest()` of the open document. */
    const isOriginal = async (original, what) => assert.equal(await digest(), /^[0-9a-f]{64}$/.test(original) ? original : await sha(original), what);
    const undoRestores = async original => { await edited(() => $('#undo').click()); await isOriginal(original, 'undo must restore the original PDF bytes'); };
    /** What the viewer's own Copy puts on the clipboard for its selection (the system clipboard is not touched). */
    const copied = () => F.evaluate(() => {
      const data = new DataTransfer();
      document.body.dispatchEvent(new ClipboardEvent('copy', { clipboardData: data, bubbles: true, cancelable: true }));
      return data.getData('text/plain');
    });
    /** Find `query` through the Find panel; { status, position, quads: per page [[x0, y0, x1, y1], ...] in page points }. */
    const find = async query => {
      if (!(await F.evaluate(() => document.getElementById('document-finder').open))) {
        await $('body').press('Meta+f');
        await until('Find opens', () => F.evaluate(() => document.getElementById('document-finder').open), 10000);
      }
      await $('#find-query').fill(''); await $('#find-query').fill(query); await $('#find-start').click();
      const status = await until(`search finished for ${query}`, () => F.evaluate(() => { const t = document.getElementById('find-status').textContent; return /searched (\d+) of \1\b|^no matching text/i.test(t) && t; }), 30000);
      await sleep(500);
      return F.evaluate(status => ({ status,
        position: document.getElementById('find-position').textContent,
        results: document.querySelectorAll('#search-results button').length,
        quads: [...document.querySelectorAll('.search-layer polygon')].map(p => {
          const xy = p.getAttribute('points').trim().split(/[ ,]+/).map(Number), xs = xy.filter((_, i) => !(i % 2)), ys = xy.filter((_, i) => i % 2);
          return [Math.min(...xs), Math.min(...ys), Math.max(...xs), Math.max(...ys)];
        }).sort((a, b) => a[1] - b[1] || a[0] - b[0]) }), status);
    };
    const closeFind = async () => { if (await F.evaluate(() => document.getElementById('document-finder').open)) await $('#document-finder form button').click(); };

    await exercise({ group, run, openDoc, closeDoc, tab, pageReady, selectWord, selectLine, edited, clickTool, until,
      get frame() { return F; }, get page() { return page(); }, fx, $, read, answerModal, exportTo, rev, openAt, tryEdit, assertEdited, typeIn, commit,
      point, settle, linePanel, undoRestores, isOriginal, digest, copied, find, closeFind, at, drag });
  } catch (e) {
    results.push({ name: 'harness', status: 'FAIL' }); console.log(`FAIL harness - ${String(e?.stack ?? e).split('\n').slice(0, 3).join(' | ')}`);
  } finally {
    stop(); await browser?.close().catch(() => {});
    if (args.includes('--keep')) console.log(`kept ${root}`); else await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
    clearTimeout(deadline);
  }
  for (const g of only) { // one verdict per group: any FAIL fails it, all N/A is N/A
    const mine = results.filter(r => r.name.startsWith(g + ' '));
    console.log(`GROUP ${g}: ${!mine.length ? 'N/A (nothing ran)' : mine.some(r => r.status === 'FAIL') ? 'FAIL' : mine.every(r => r.status === 'N/A') ? 'N/A' : 'PASS'}`);
  }
  const c = s => results.filter(r => r.status === s).length;
  console.log(`\n${c('PASS')} PASS, ${c('FAIL')} FAIL, ${c('N/A')} N/A`);
  process.exitCode = c('FAIL') || only.some(g => !results.some(r => r.name.startsWith(g + ' ') && r.status === 'PASS')) ? 1 : 0;
}
