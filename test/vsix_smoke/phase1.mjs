#!/usr/bin/env node
// VSIX smoke for the 0.2.0 data workflows (B1-B6, G1-G3, R-GATE) plus the writers' malformed cases, in ONE disposable profile.
//
// Usage (repo root):  DFV_VSIX=<vsix> node test/vsix_smoke/phase1.mjs [--keep] [--only <regex on step names>]
// Env: DFV_REF_PYTHON (python with openpyxl, duckdb, pyarrow, pandas, xlsxwriter, cryptography, h5py; default myproject),
//      DFV_PDFLATEX, DFV_PDFTOTEXT, DFV_SMOKE_TIMEOUT_MS (per wait, default 30000).
// Every file is a synthetic copy in a temporary workspace; each result file is read back by an independent reader, and files
// that must not change are compared by SHA-256. The text clipboard is restored afterwards (B5 needs the real one).
// Exit code: 0 if no FAIL.
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import net from 'node:net';
import { spawn, execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { activationLog, codeCli, descendants, samplePdf, vscodeExecutable, vsixManifest } from './helpers.mjs';

const { chromium } = createRequire(import.meta.url)('playwright');
const args = process.argv.slice(2);
const vsix = path.resolve(process.env.DFV_VSIX ?? '');
const only = args.includes('--only') ? new RegExp(args[args.indexOf('--only') + 1]) : /./;
const PY = process.env.DFV_REF_PYTHON || '/Users/macc/miniforge3/envs/myproject/bin/python';
const PDFLATEX = process.env.DFV_PDFLATEX || path.join(os.homedir(), 'texlive-dfv/2026/bin/universal-darwin/pdflatex');
const PDFTOTEXT = process.env.DFV_PDFTOTEXT || path.join(path.dirname(PY), 'pdftotext');
const timeout = +(process.env.DFV_SMOKE_TIMEOUT_MS || 30000);
const here = n => fileURLToPath(new URL(n, import.meta.url));
const sleep = ms => new Promise(r => setTimeout(r, ms));
const sha = async f => crypto.createHash('sha256').update(await fs.readFile(f)).digest('hex');
/** Run a reference-reader snippet and parse its JSON. */
const ref = (code, ...a) => JSON.parse(execFileSync(PY, ['-I', '-c', `import sys,json\n${code}`, ...a], { maxBuffer: 1 << 26 }).toString());
const results = [];
const PASSWORD = 'smoke-pass-1';

async function main() {
  const manifest = vsixManifest(vsix), extId = `${manifest.publisher}.${manifest.name}`;
  const root = await fs.mkdtemp('/tmp/dfvq-');
  const user = path.join(root, 'user'), exts = path.join(root, 'extensions'), ws = path.join(root, 'ws'), fx = path.join(root, 'fx');
  await fs.mkdir(path.join(user, 'User'), { recursive: true }); await fs.mkdir(ws);
  execFileSync(PY, [here('make_table_fixtures.py'), fx, PASSWORD], { stdio: 'pipe' });
  const settingsFile = path.join(user, 'User', 'settings.json');
  const settings = extra => fs.writeFile(settingsFile, JSON.stringify({
    'workbench.startupEditor': 'none', 'security.workspace.trust.enabled': false, 'extensions.autoUpdate': false,
    'extensions.ignoreRecommendations': true, 'update.mode': 'none', 'telemetry.telemetryLevel': 'off', 'window.dialogStyle': 'custom',
    'window.confirmBeforeClose': 'never', 'workbench.editorAssociations': { '*.pdf': 'dataFileViewer.pdf' },
    'workbench.colorTheme': 'Dark Modern',
    'dataFileViewer.maxResultRows': 0, 'dataFileViewer.formulaEditing': false, ...extra,
  }));
  await settings({});
  const profileArgs = ['--user-data-dir', user, '--extensions-dir', exts];
  const env = { ...process.env }; delete env.ELECTRON_RUN_AS_NODE;
  let child, browser, clipboard;
  const stop = () => { if (child?.pid) try { process.kill(-child.pid, 'SIGKILL'); } catch {} };
  const deadline = setTimeout(() => { stop(); console.error('Phase 1 smoke exceeded its deadline.'); process.exit(1); }, 45 * 60000);
  try {
    execFileSync(codeCli(), [...profileArgs, '--install-extension', vsix, '--force'], { stdio: 'pipe', timeout: 60000 });
    const probe = net.createServer(); await new Promise(r => probe.listen(0, '127.0.0.1', r));
    const port = probe.address().port; await new Promise(r => probe.close(r));
    child = spawn(vscodeExecutable(), [...profileArgs, `--remote-debugging-port=${port}`, '--disable-gpu', '--disable-workspace-trust',
      '--disable-extension', 'GitHub.copilot-chat', '--skip-welcome', '--skip-release-notes', '--disable-telemetry', '--new-window', ws],
    { env, detached: true, stdio: 'ignore' });
    for (let i = 0; i < 120 && !browser; i++) try { browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 1000 }); } catch { await sleep(250); }
    assert.ok(browser, 'VS Code debugging endpoint');
    const page = () => browser.contexts()[0]?.pages().at(-1);
    const frames = () => (page()?.frames() ?? []).filter(f => f.url().includes('vscode-webview'));
    const waitFor = async (what, fn, ms = timeout) => { for (const end = Date.now() + ms; Date.now() < end;) { const v = await fn().catch(() => undefined); if (v) return v; await sleep(200); } throw new Error(`timed out: ${what}`); };
    await waitFor('workbench', async () => page()?.locator('.monaco-workbench').count());
    await sleep(2000); browser.contexts()[0].setDefaultTimeout(10000);

    // ------------------------------------------------------------------ driving helpers
    const copy = async (name, as = name) => { const dst = path.join(ws, as); await fs.copyFile(path.join(fx, name), dst); return dst; };
    const launch = file => execFileSync(codeCli(), [...profileArgs, '-r', file], { stdio: 'pipe', timeout: 30000 });
    const activeFrame = async frame => {
      for (let ancestor = frame; ancestor.parentFrame(); ancestor = ancestor.parentFrame()) {
        const element = await ancestor.frameElement();
        try {
          if (!await element.isVisible()) return false;
        } finally { await element.dispose(); }
      }
      return true;
    };
    /** Open a file and wait for its active webview, since background editors can also recreate frames. */
    const open = async (file, selector = '#results') => {
      const known = new Set(frames()); launch(file);
      return waitFor(`${path.basename(file)} webview`, async () => {
        const tabs = page().locator('.tab.active');
        const labels = await tabs.evaluateAll(items => items.map(item => item.getAttribute('aria-label') ?? ''));
        if (!labels.some(label => label.includes(path.basename(file)))) return;
        for (const f of frames()) if (!known.has(f) && await f.locator(selector).count() && await activeFrame(f)) return f;
      });
    };
    const grid = frame => waitFor('grid rows', async () => await frame.locator('#results td[data-r]').count() && frame);
    const cell = (frame, r, c) => frame.locator(`#results td[data-r="${r}"][data-c="${c}"]`);
    const row = async (frame, r) => (await frame.locator(`#results td[data-r="${r}"]`).allInnerTexts()).map(s => s.trim());
    const idle = frame => waitFor('query finished', async () => /Run/.test(await frame.locator('#run-btn').innerText()));
    const runSql = async (frame, sql, wait = true) => {
      await frame.locator('#editor .cm-content').click({ position: { x: 5, y: 5 } }); await page().keyboard.press('Meta+A'); await page().keyboard.insertText(sql); await page().keyboard.press('Escape'); // closes a completion popup over Run
      await frame.locator('#run-btn').click(); await sleep(400); if (wait) await idle(frame);
    };
    const gridText = frame => frame.locator('#results').innerText();
    const toasts = () => page().locator('.notification-toast').allInnerTexts();
    const toast = (re, ms) => waitFor(`notification ${re}`, async () => (await toasts()).find(t => re.test(t)), ms);
    const clearToasts = async () => {
      if (!await page().locator('.notification-toast').count()) return;
      await page().keyboard.press('F1'); await page().locator('.quick-input-widget input.input').first().fill('>Notifications: Clear All Notifications', { timeout: 3000 }); await sleep(300); await page().keyboard.press('Enter'); await sleep(200);
    };
    const input = async (text, title) => { // a VS Code input box
      const box = page().locator('.quick-input-widget input.input').first();
      await waitFor(`input box ${title ?? ''}`, async () => await box.isVisible() && (!title || title.test(await page().locator('.quick-input-widget').innerText())));
      await box.fill(text); await page().keyboard.press('Enter');
    };
    const closeAll = async () => {
      for (let i = 0; i < 12 && await page().locator('.tabs-container .tab').count(); i++) {
        const d = page().locator('.monaco-dialog-box'); if (await d.count()) await page().keyboard.press('Escape');
        await page().locator('.tabs-container .tab').first().click({ timeout: 2000 }).catch(() => {}); // Closing a focused chart can swallow the driver's reply to its own key press, which has no time limit.
        await Promise.race([page().keyboard.press('Meta+W'), sleep(5000)]); await sleep(300);
        const no = page().locator('.monaco-dialog-box .monaco-button', { hasText: "Don't Save" }); if (await no.count()) await no.click();
      }
      await waitFor('table workers released', async () => !workers('dfv-table').length, 20000).catch(() => {});
    };
    const workers = name => descendants(child.pid).filter(p => new RegExp(`/${name}(\\s|$)`).test(p.command));
    const unlock = async frame => { await frame.locator('#safe-mode-check').uncheck(); await waitFor('backup', async () => (await frame.locator('#status').innerText()).includes('Backup created')); };
    /** Type into the cell editor and press Save; the caller checks the outcome. */
    const edit = async (frame, r, c, value) => {
      await cell(frame, r, c).dblclick(); await frame.locator('.cell-inspector-panel:not(.formula-inspector) .cm-content').click();
      await page().keyboard.press('Meta+A'); await page().keyboard.insertText(value);
      await frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ }).click();
    };
    const editStatus = frame => waitFor('edit finished', async () => {
      if (!await frame.locator('.cell-inspector-panel').count()) return 'closed';
      const s = await frame.locator('.cell-inspector-status').innerText(); return s && !/Saving/.test(s) && s;
    });
    const derive = async (frame, column, name, sql) => {
      const at = (await frame.locator('#results thead th .th-label').allInnerTexts()).indexOf(column); assert.ok(at >= 0, `column ${column}`);
      await frame.locator('#results thead th').nth(at).locator('.th-derive-btn').click();
      await input(name, /Column name/); await input(sql, /SQL expression/);
      await waitFor('generated SQL', async () => (await frame.locator('#editor .cm-content').innerText()).includes(name));
      await frame.locator('#run-btn').click(); await sleep(400); await idle(frame);
    };
    const step = async (name, fn) => {
      if (!only.test(name)) return;
      const t = Date.now();
      try { const note = await fn(); results.push('PASS'); console.log(`PASS ${name}${note ? ' - ' + note : ''} (${Date.now() - t} ms)`); }
      catch (e) {
        results.push('FAIL');
        const texts = []; for (const f of frames()) texts.push((await f.locator('body').innerText().catch(() => '')).replace(/\s+/g, ' ').slice(0, 200));
        console.log(`FAIL ${name} - ${String(e.message).split('\n').slice(0, 16).join(' / ').slice(0, 1200)}\n     toasts ${JSON.stringify((await toasts().catch(() => [])).map(x => x.slice(0, 300)))}\n     webviews ${JSON.stringify(texts.filter(Boolean))}`);
        if (args.includes('--keep')) await page().screenshot({ path: path.join(root, `${results.length}.png`) }).catch(() => {});
      }
      await page().keyboard.press('Escape').catch(() => {}); await clearToasts().catch(() => {}); await closeAll().catch(() => {}); await settings({});
      const left = workers('dfv-table').length; if (left) console.log(`     NOTE ${left} dfv-table worker(s) still running after every tab was closed`);
    };
    const unchanged = async (file, before) => assert.equal(await sha(file), before, `${path.basename(file)} bytes unchanged`);

    // ------------------------------------------------------------------ B3
    for (const ext of ['xlsb', 'ods', 'xls']) await step(`B3 ${ext} opens read-only`, async () => {
      const file = await copy(`sample.${ext}`), before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select * from "Data"');
      const text = await gridText(frame);
      for (const v of ['alpha', 'beta', 'gamma', '10.5', '20.25', '30']) assert.ok(text.includes(v), `${v} in ${text.slice(0, 200)}`);
      await cell(frame, 1, 1).dblclick(); await frame.locator('.cell-inspector-panel').waitFor();
      assert.equal(await frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ }).count(), 0, 'no Save control');
      await unchanged(file, before);
    });
    await step('B3 encrypted xlsx: wrong then right password', async () => {
      const file = await copy('locked.xlsx'), before = await sha(file), known = new Set(frames()); launch(file);
      await input('not-the-password', /Open encrypted workbook/); await input(PASSWORD, /Incorrect workbook password/);
      const frame = await waitFor('locked grid', async () => { for (const f of frames()) if (!known.has(f) && await f.locator('#results td[data-r]').count()) return f; });
      assert.match(await gridText(frame), /gamma/); await unchanged(file, before);
      // The password must be nowhere in the profile, workspace or extension logs.
      const hit = execFileSync('/bin/sh', ['-c', 'grep -rlF -e "$1" -e not-the-password "$2" "$3" 2>/dev/null || true', 'sh', PASSWORD, user, ws]).toString().trim();
      assert.equal(hit, '', `password found in ${hit}`);
    });
    await step('B3 encrypted xlsx: cancelled prompt opens nothing', async () => {
      const file = await copy('locked.xlsx', 'locked2.xlsx'), before = await sha(file); launch(file);
      await waitFor('prompt', async () => /Open encrypted workbook/.test(await page().locator('.quick-input-widget').innerText()));
      await page().keyboard.press('Escape'); await sleep(1500);
      for (const f of frames()) assert.equal(await f.locator('#results td[data-r]').count(), 0); await unchanged(file, before);
      await waitFor('worker of the cancelled opening released', async () => !workers('dfv-table').length);
      await page().keyboard.press('Meta+W'); // clicking a failed tab would open the file again and prompt again
    });

    // ------------------------------------------------------------------ B4
    await step('B4 named range and Excel table are SQL targets', async () => {
      const file = await copy('book.xlsx'), before = await sha(file), frame = await grid(await open(file));
      // Targets are listed by their SQL name; take the ones that hold the two names.
      const list = await waitFor('targets', async () => { const t = await frame.locator('#query-target option').allInnerTexts(); return t.some(x => /Picked/.test(x)) && t; }).catch(async () => { throw new Error(`Picked not offered: ${JSON.stringify(await frame.locator('#query-target option').allInnerTexts())}`); });
      const values = await frame.locator('#query-target option').evaluateAll(o => o.map(x => [x.textContent, x.value]));
      await runSql(frame, 'select * from "Picked"'); assert.match(await gridText(frame), /left[\s\S]*7[\s\S]*right[\s\S]*8/);
      await runSql(frame, 'select name, score from "ScoresTbl" where score > 15 order by score'); assert.deepEqual(await row(frame, 1), ['gamma', '30']);
      await unchanged(file, before); return JSON.stringify(values.filter(v => /Picked|ScoresTbl/.test(v[0]))).slice(0, 160) || String(list.length);
    });
    await step('B4 validation consent: declined keeps bytes, accepted saves', async () => {
      const file = await copy('book.xlsx'), before = await sha(file), frame = await grid(await open(file));
      const orig = path.join(fx, 'book.xlsx'); await unlock(frame); await runSql(frame, 'select * from "ScoresTbl"');
      const at = (await frame.locator('#results thead th .th-label').allInnerTexts()).indexOf('score');
      const dialog = page().locator('.monaco-dialog-box');
      await edit(frame, 1, at, '99'); await dialog.waitFor(); assert.match(await dialog.innerText(), /C3[\s\S]*data-validation/);
      await dialog.locator('.monaco-button', { hasText: 'Cancel' }).click(); await editStatus(frame); await unchanged(file, before);
      await frame.locator('.cell-inspector-close').click().catch(() => {});
      await edit(frame, 1, at, '99'); await dialog.waitFor(); await dialog.locator('.monaco-button', { hasText: 'Save anyway' }).click(); await editStatus(frame);
      await waitFor('file saved', async () => await sha(file) !== before);
      const r = ref(`import openpyxl,zipfile
a,b=zipfile.ZipFile(sys.argv[1]),zipfile.ZipFile(sys.argv[2])
w=openpyxl.load_workbook(sys.argv[2]); s=w['Data']
print(json.dumps(dict(c3=s['C3'].value,c2=s['C2'].value,c4=s['C4'].value,f=s['E2'].value,names=list(w.defined_names),tables=list(s.tables),dv=[str(v.sqref) for v in s.data_validations.dataValidation],
changed=[n for n in a.namelist() if a.read(n)!=(b.read(n) if n in b.namelist() else None)],extra=[n for n in b.namelist() if n not in a.namelist()])))`, orig, file);
      assert.equal(r.c3, 99); assert.equal(r.c2, 10.5); assert.equal(r.c4, 30); assert.equal(r.f, '=SUM(C2:C4)+Other!A1');
      assert.deepEqual(r.names, ['Picked']); assert.deepEqual(r.tables, ['ScoresTbl']); assert.deepEqual(r.dv, ['C2:C4']);
      assert.deepEqual(r.changed.filter(n => !/sheet1\.xml$|workbook\.xml$/.test(n)), [], `only the sheet (and recalculation flag) changed: ${r.changed}`); assert.deepEqual(r.extra, []);
      return `changed parts ${r.changed}`;
    });
    await step('B4 protected worksheet refuses edits', async () => {
      const file = await copy('book.xlsx', 'locked-sheet.xlsx'), before = await sha(file), frame = await grid(await open(file));
      await unlock(frame); await runSql(frame, 'select * from "Locked"');
      await cell(frame, 1, 1).dblclick(); await frame.locator('.cell-inspector-panel').waitFor();
      const save = frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ });
      if (await save.count()) {
        await frame.locator('.cell-inspector-panel .cm-content').click(); await page().keyboard.press('Meta+A'); await page().keyboard.insertText('5'); await save.click();
        const s = await editStatus(frame); assert.notEqual(s, 'closed', 'the edit must be refused'); await unchanged(file, before); return s.slice(0, 160);
      }
      await unchanged(file, before); return 'no Save control';
    });

    // ------------------------------------------------------------------ B2
    for (const key of ['Enter', 'F2', 'dblclick']) await step(`B2 formula inspector by ${key}, Esc closes`, async () => {
      const file = await copy('book.xlsx', `b2-${key}.xlsx`), before = await sha(file), frame = await grid(await open(file));
      await frame.locator('#table-list').getByText('Data', { exact: true }).first().click(); await idle(frame);
      const e2 = cell(frame, 1, 4); await e2.waitFor();
      if (key === 'dblclick') await e2.dblclick(); else { await e2.click(); await e2.focus(); await page().keyboard.press(key); }
      const panel = frame.locator('.formula-inspector'); await panel.waitFor(); const text = await panel.innerText();
      assert.ok(text.includes('=SUM(C2:C4)+Other!A1') || text.includes('SUM(C2:C4)+Other!A1'), text); assert.match(text, /160\.75/); assert.match(text, /Open Other/, JSON.stringify(text));
      assert.ok(await panel.locator('.formula-swatch').count() >= 1, 'coloured precedent'); assert.equal(await panel.locator('button', { hasText: /^Save$/ }).count(), 0);
      await page().keyboard.press('Escape'); await panel.waitFor({ state: 'detached' });
      assert.equal(await page().locator('.tab.dirty').count(), 0); await unchanged(file, before);
    });

    // ------------------------------------------------------------------ B1
    await step('B1 MAT v7.3 opens and a slice matches h5py', async () => {
      const file = path.join(ws, 'native_v73.mat'); await fs.copyFile(here('../../native/crates/mat/tests/fixtures/native_v73.mat'), file);
      const before = await sha(file), frame = await open(file, '#catalog');
      await frame.locator('#catalog button', { hasText: /^tensor/ }).click();
      await frame.locator('[aria-label="Dimension 3 start"]').waitFor();
      const want = ref(`import h5py
a=h5py.File(sys.argv[1])['tensor'][()].T
print(json.dumps(dict(shape=a.shape,page=a[:,:,1].tolist() if a.ndim==3 else None, row=a[1:2,:,1:2].ravel().tolist())))`, file);
      for (const [d, s, c] of [[1, 2, 1], [2, 1, want.shape[1]], [3, 2, 1]]) {
        await frame.locator(`[aria-label="Dimension ${d} start"]`).fill(String(s)); await frame.locator(`[aria-label="Dimension ${d} count"]`).fill(String(c));
      }
      await frame.getByRole('button', { name: 'Read slice' }).click(); await waitFor('slice', async () => /Read-only/.test(await frame.locator('#status').innerText()));
      const cells = await frame.locator('#data td.value').allInnerTexts(); const nums = cells.map(Number);
      for (const v of want.row) assert.ok(nums.includes(v), `${v} in ${cells}`);
      assert.equal(await frame.getByRole('button', { name: /^Save/ }).count(), 0); await unchanged(file, before);
      return `tensor ${want.shape} row ${want.row}; cells ${cells.slice(0, 16)}`;
    });

    // ------------------------------------------------------------------ G1 / G2 / G3
    await step('G1 120,005-row result scrolls to the exact last row', async () => {
      const file = await copy('big.csv'), before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select * from "big" order by id');
      assert.match(await gridText(frame), /120,005/);
      const last = await waitFor('last row', async () => {
        await frame.locator('#results').evaluate(e => { e.scrollTop = e.scrollHeight; }); await sleep(300);
        const c = cell(frame, 120004, 0); return await c.count() && /120004/.test((await c.innerText()).replace(/[,.\s]/g, '')) && row(frame, 120004);
      });
      assert.deepEqual(last.map(s => s.replace(/[,.\s]/g, '')), ['120004', '240008']);
      await frame.locator('#results').evaluate(e => { e.scrollTop = e.scrollHeight / 2; });
      await waitFor('middle rows', async () => { const t = await frame.locator('#results td[data-r]').first(); const r = +(await t.getAttribute('data-r')); return r > 50000 && (await t.innerText()).replace(/[,.\s]/g, '') === String(r); });
      // A whole-result sort runs in the worker.
      await frame.locator('#results thead th').first().locator('.th-sort-btn').click(); await idle(frame);
      await frame.locator('#results thead th').first().locator('.th-sort-btn').click(); await idle(frame);
      await waitFor('descending first row', async () => (await cell(frame, 0, 0).innerText()).replace(/[,.\s]/g, '') === '120004');
      await unchanged(file, before);
    });
    await step('G2 queryTimeoutSeconds = 1 stops a long query; 0 rows lost afterwards', async () => {
      await settings({ 'dataFileViewer.queryTimeoutSeconds': 1 }); await sleep(1500);
      const file = await copy('big.csv', 'timeout.csv'), frame = await grid(await open(file)), t = Date.now();
      await runSql(frame, 'select count(*) from "timeout" a, "timeout" b where (a.id * b.id) % 7919 = 3 and a.twice < b.twice + a.id % 5');
      const ms = Date.now() - t, text = await gridText(frame);
      assert.match(text + (await frame.locator('#status').innerText()), /time|limit|deadline|stopped/i); assert.ok(ms < 15000, `${ms} ms`);
      await runSql(frame, 'select count(*) as n from "timeout"'); assert.match(await gridText(frame), /120,?005/);
      return `${ms} ms: ${text.slice(0, 140)}`;
    });
    await step('G2 queryMemoryMB small refuses a query that needs more', async () => {
      await settings({ 'dataFileViewer.queryMemoryMB': 256 }); await sleep(1500);
      const file = await copy('million.parquet', 'memory.parquet'), frame = await grid(await open(file));
      await runSql(frame, 'select v, count(*) over (partition by t % 3 order by v, t) as n from "memory" order by n, v desc');
      const text = await gridText(frame); assert.match(text, /memory|requested resources/i);
      await runSql(frame, 'select count(*) as n from "memory"'); assert.match(await gridText(frame), /1,?000,?000/); return text.slice(0, 160);
    });
    await step('G3 cmd-click adds a column to the open plot and takes it out again', async () => {
      // DFV_TWO_SERIES=file,columnA,columnB runs the same clicks on a copy of a file of your own.
      const [own, a = 'first', b = 'extra'] = (process.env.DFV_TWO_SERIES ?? '').split(',');
      const file = own ? path.join(ws, `two${path.extname(own)}`) : await copy('million.parquet', 'two.parquet');
      if (own) await fs.copyFile(own, file);
      const before = await sha(file), frame = await grid(await open(file));
      const width = () => frame.locator('.sidebar').evaluate(e => e.offsetWidth);
      const edge = await frame.locator('#tables-resize').boundingBox();
      await page().mouse.move(edge.x + 3, edge.y + 200); await page().mouse.down(); await page().mouse.move(edge.x - 150, edge.y + 200, { steps: 5 }); await page().mouse.up();
      assert.ok(await width() < 90, `the table list was dragged narrower: ${await width()}`);
      if (process.env.DFV_SHOT) await page().screenshot({ path: process.env.DFV_SHOT.replace('.png', '-tables.png') });
      if (!own) await runSql(frame, 'select t, v as first, v * 1000 as extra from "two" limit 5000');
      const known = new Set(frames());
      const button = c => frame.locator('#results thead th', { hasText: new RegExp(`\\b${c}\\b`) }).first().locator('.th-plot-btn');
      const title = async () => { for (const f of frames()) if (!known.has(f) && await f.locator('.chart-title').count()) return f.locator('.chart-title').innerText(); };
      const shows = (what, yes, no) => waitFor(what, async () => { const t = await title(); return t && yes.every(c => t.includes(c)) && !no.some(c => t.includes(c)) && t; });
      await button(a).click(); await shows('one series', [a], [b]);
      await button(b).click({ modifiers: ['Meta'] }); const both = await shows('two series', [a, b], []);
      if (process.env.DFV_SHOT) await page().screenshot({ path: process.env.DFV_SHOT });
      await button(b).click({ modifiers: ['Meta'] }); await shows('one series again', [a], [b]);
      await unchanged(file, before); return both;
    });
    await step('G3 million-point chart is reduced, and zoom returns exact points', async () => {
      const file = await copy('million.parquet'), before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select t, v from "million"'); await frame.locator('#plot-axis').selectOption({ label: 't' }).catch(() => {});
      const known = new Set(frames());
      await frame.locator('#results thead th').nth(1).locator('.th-plot-btn').click();
      const chart = await waitFor('chart', async () => { for (const f of frames()) if (!known.has(f) && await f.locator('.chart-title').count() && (await f.locator('.chart-title').innerText()).includes('reduced')) return f; });
      const title = await chart.locator('.chart-title').innerText(); assert.match(title, /1,000,000 points, reduced to 2,000 x buckets/);
      const box = await chart.locator('.chart-canvas').boundingBox(); assert.ok(await chart.locator('canvas').count());
      const y = box.y + box.height / 2; // brush a narrow range in the middle
      await page().mouse.move(box.x + box.width * 0.5, y); await page().mouse.down(); await page().mouse.move(box.x + box.width * 0.54, y, { steps: 8 }); await page().mouse.up();
      const zoomed = await waitFor('exact points after zoom', async () => { const t = await chart.locator('.chart-title').innerText(); return !t.includes('reduced') && t; });
      await chart.locator('.chart-reset').click(); await waitFor('reduced again', async () => (await chart.locator('.chart-title').innerText()).includes('1,000,000'));
      await unchanged(file, before); return `${title} -> ${zoomed}`;
    });

    // ------------------------------------------------------------------ DR-18 to DR-21, DR-23: grid, SQL and charts
    /** Cell texts of the rows the grid holds now (all of a small result). */
    const cells = frame => frame.locator('#results').evaluate(e => [...e.querySelectorAll('tbody tr')].map(tr => [...tr.querySelectorAll('td[data-r]')].map(td => td.textContent)).filter(r => r.length));
    const errorText = async frame => (await frame.locator('#results .error').allInnerTexts()).join(' ');
    /** The same rows, sampled for a while, so a late reply would be noticed. */
    const holds = async (frame, want, ms = 5000) => {
      for (const end = Date.now() + ms; Date.now() < end; await sleep(250)) { assert.deepEqual(await cells(frame), want); assert.equal(await errorText(frame), ''); }
    };
    const twoTables = async name => {
      const file = path.join(ws, `${name}.duckdb`);
      ref(`import duckdb
with duckdb.connect(sys.argv[1]) as c:
    c.execute("create table big as select i as id, i*2 as twice from range(120005) r(i)")
    c.execute("create table small as select * from (values (1,'one'),(2,'two'),(3,'three')) v(id,label)")
print('null')`, file);
      return file;
    };
    const LONG = 'select count(*) from big a, big b where (a.id * b.id) % 7919 = 3 and a.twice < b.twice + a.id % 5';
    /** Start a query that does not finish on its own, check the loading state, cancel it. */
    const cancelLong = async frame => {
      await runSql(frame, LONG, false); await sleep(1500);
      assert.match(await frame.locator('#run-btn').innerText(), /Cancel/, 'loading state');
      assert.match(await frame.locator('#status').innerText(), /Running/);
      await frame.locator('#run-btn').click(); await idle(frame);
      await waitFor('cancel message', async () => /Query cancelled/.test(await errorText(frame)));
      assert.deepEqual(await cells(frame), []);
    };

    await step('DR-18 million-row windowed result: exact first, middle and last rows under sort and filter', async () => {
      const file = await copy('million.parquet', 'windowed.parquet'), before = await sha(file), frame = await grid(await open(file));
      const results = frame.locator('#results');
      const check = async (count, want) => {
        for (const target of [0, count >> 1, count - 1, count >> 1, 0]) {
          await results.evaluate((e, [target, count]) => {
            const visible = Math.ceil(e.clientHeight / e.querySelector('td[data-r]').parentElement.offsetHeight);
            // Above 8M px (virtualWindow.ts MAX_SCROLL_PX) the scrollbar maps proportionally onto the rows.
            e.scrollTop = Math.min(1, Math.max(0, target - 5) / (count - visible)) * (8_000_000 - e.clientHeight);
          }, [target, count]);
          const seen = await waitFor(`rows around ${target}`, async () => {
            const s = await results.evaluate(e => ({ loading: e.querySelectorAll('tr.row-loading').length,
              rows: [...e.querySelectorAll('tbody tr')].map(tr => [...tr.querySelectorAll('td[data-r]')]).filter(t => t.length).map(t => [+t[0].dataset.r, t[0].textContent, t[1].textContent]) }));
            return !s.loading && s.rows.some(r => r[0] === target) && s.rows;
          });
          assert.deepEqual(seen.map(([r, t, twice]) => [r, +t.replaceAll(',', ''), +twice.replaceAll(',', '')]),
            seen.map((_, i) => [seen[0][0] + i, want(seen[0][0] + i), 2 * want(seen[0][0] + i)]), `contiguous rows around ${target}`);
          assert.equal(await frame.locator('#window-status').innerText(), '', 'nothing left loading');
          assert.equal(await results.locator(`td[data-r="${count}"]`).count(), 0);
        }
      };
      const descending = async () => {
        for (let i = 0; i < 2; i++) { await results.locator('thead th').first().locator('.th-sort-btn').click(); await sleep(400); await idle(frame); }
      };
      await runSql(frame, 'select t, t * 2 as twice from "windowed" order by t'); assert.match(await gridText(frame), /1,000,000/);
      await check(1_000_000, r => r);
      await descending(); await check(1_000_000, r => 999_999 - r);
      await runSql(frame, 'select t, t * 2 as twice from "windowed" where t % 2 = 1 order by t'); assert.match(await gridText(frame), /500,000/);
      await check(500_000, r => 2 * r + 1);
      await descending(); await check(500_000, r => 999_999 - 2 * r);
      await unchanged(file, before);
    });
    await step('DR-19 rapid SQL, table selection and cancel: the latest result owns the grid', async () => {
      const file = await twoTables('rapid'), before = await sha(file), frame = await grid(await open(file));
      const table = name => frame.locator(`.table-item[data-table="${name}"]`).click();
      const type = async sql => { await frame.locator('#editor .cm-content').click({ position: { x: 5, y: 5 } }); await page().keyboard.press('Meta+A'); await page().keyboard.insertText(sql); await page().keyboard.press('Shift+Enter'); };
      const settled = async () => { await idle(frame); await sleep(1000); await idle(frame); };
      const small = [['1', 'one'], ['2', 'two'], ['3', 'three']];
      for (let i = 0; i < 4; i++) {
        await type('select id from big where id % 3 = 0 order by id desc'); await table('small');
        await type('select * from big where twice > 10 order by id'); await table('big'); await table('small');
      }
      await settled(); await holds(frame, small);
      await cancelLong(frame);
      await runSql(frame, 'select label from small where id = 2'); await holds(frame, [['two']]);
      await table('big'); await table('small'); await settled(); await holds(frame, small, 3000);
      await unchanged(file, before);
    });
    await step('DR-20 empty match, large result and invalid query: distinct states, grid recovers in the same tab', async () => {
      const file = await twoTables('states'), before = await sha(file), frame = await grid(await open(file));
      const footer = () => frame.locator('#results .results-footer').allInnerTexts().then(t => t.join(' ').trim());
      const columns = () => frame.locator('#results thead th .th-label').allInnerTexts();
      for (let round = 0; round < 3; round++) {
        await runSql(frame, 'select * from big where id < 0');
        await waitFor('empty result', async () => /^0 (of 0 )?rows shown/.test(await footer()));
        assert.deepEqual(await cells(frame), []); assert.deepEqual(await columns(), ['id', 'twice']); assert.equal(await errorText(frame), '');
        await runSql(frame, 'select * from big order by id');
        await waitFor('large result', async () => /^120,005 /.test(await footer()) && (await cell(frame, 0, 0).innerText()) === '0');
        assert.equal(await errorText(frame), '');
        await runSql(frame, 'select * from big where (');
        await waitFor('syntax error', async () => /syntax/i.test(await errorText(frame)));
        assert.deepEqual(await cells(frame), []); assert.equal(await footer(), '');
      }
      await cancelLong(frame);
      await runSql(frame, 'select label from small order by id'); await holds(frame, [['one'], ['two'], ['three']], 2000);
      await unchanged(file, before);
    });
    await step('DR-21 SQL draft and editor selection survive layout toggles, a tab switch and reopening', async () => {
      await settings({ 'workbench.editor.enablePreview': false }); await sleep(1500);
      const file = await copy('calc.csv', 'drafts.csv'), other = await copy('calc.csv', 'drafts-other.csv'), before = await sha(file);
      let frame = await grid(await open(file));
      const draft = '-- keep "quoted" text; and this comment\nSELECT "price" AS "Unit Price; TL", \'first\nsecond -- not a comment\' AS note /* block\ncomment */\nFROM "drafts" WHERE "id" = 1';
      const content = () => frame.locator('#editor .cm-content'), lines = () => frame.locator('#editor .cm-line');
      const arrow = () => frame.locator('#editor .cm-sqlLayoutGutter [title]').last();
      const expanded = async () => (await arrow().getAttribute('title')).startsWith('Collapse');
      const clickArrow = async () => {
        const was = await expanded();
        const b = await arrow().boundingBox(); await page().mouse.click(b.x + b.width / 2, b.y + b.height / 2); await waitFor('layout toggled', async () => await expanded() !== was);
      };
      /** The document exactly, read in the multiline layout. */
      const doc = async () => { if (!await expanded()) await clickArrow(); return (await lines().allTextContents()).join('\n'); };
      await content().focus(); await sleep(150); await content().fill(draft);
      assert.equal(await doc(), draft);
      for (let i = 0; i < 2; i++) {
        await content().focus(); await page().keyboard.press('Alt+Enter');
        assert.equal(await expanded(), false); assert.equal(await lines().count(), 1, 'horizontal layout');
        await clickArrow(); assert.equal(await expanded(), true); assert.equal(await doc(), draft);
      }
      await lines().locator('span').filter({ hasText: /^1$/ }).dblclick();
      await open(other); await sleep(500);
      await page().locator('.tabs-container .tab').filter({ hasText: 'drafts.csv' }).click(); await sleep(800);
      await content().focus(); await page().keyboard.insertText('2');
      const edited = draft.replace('"id" = 1', '"id" = 2');
      assert.equal(await doc(), edited, 'the selection was still there to replace');
      await sleep(600); await closeAll();
      frame = await grid(await open(file));
      await waitFor('preview SQL', async () => /LIMIT 100/.test(await content().innerText()));
      await waitFor('draft kept', async () => await frame.locator('#query-undo').isEnabled());
      await idle(frame); await frame.locator('#query-undo').click();
      assert.equal(await doc(), edited, 'Undo restores the draft');
      await frame.locator('#run-btn').click(); await sleep(400); await idle(frame);
      assert.deepEqual(await cells(frame), [['3', 'first\nsecond -- not a comment']]);
      await closeAll();
      await settings({ 'dataFileViewer.previewFirstTableOnOpen': false }); await sleep(1500);
      frame = await open(file);
      await waitFor('draft in the editor', async () => (await content().innerText()).includes('Unit Price'));
      assert.equal(await doc(), edited, 'the draft itself is restored');
      await unchanged(file, before);
    });

    // A file written by the macro pipeline's own writer. core.py is run from a copy; no config file is read or imported.
    const macroWrite = (name, table, columns) => {
      const core = process.env.DFV_MACRO_CORE || path.join(os.homedir(), 'Desktop/Kod/Projects/Python/4th_year_bilkent/macro_project/macro_parts/core.py');
      execFileSync(PY, ['-I', '-B', '-c', `import sys,os,shutil,datetime as dt
out, core = sys.argv[1], sys.argv[2]
os.makedirs(out + '/gen', exist_ok=True); shutil.copy(core, out + '/gen/core.py'); sys.path.insert(0, out + '/gen')
import core, polars as pl
core.save_tables_to_duckdb({'${table}': pl.DataFrame(${columns})}, out, '${name}')`, ws, core], { stdio: 'pipe', timeout: 120000 });
      return path.join(ws, name);
    };
    const plot = async (frame, column) => {
      const known = new Set(frames());
      await frame.locator('#results thead th', { hasText: new RegExp(`\\b${column}\\b`) }).first().locator('.th-plot-btn').click();
      return waitFor('chart', async () => { for (const f of frames()) if (!known.has(f) && await f.locator('.chart-canvas canvas').count()) return f; });
    };
    await step('DR-23 macro-writer date/value plot: four points with exact dates and values', async () => {
      const file = macroWrite('macro4.duckdb', 'series', `{'date': [dt.date(2024, 1, 2), dt.date(2024, 3, 15), dt.date(2024, 7, 1), dt.date(2024, 12, 31)], 'value': [1.5, -2.25, 100.5, 4.0]}`);
      const before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select date, value from "series" order by date');
      const chart = await plot(frame, 'value');
      assert.match(await chart.locator('.chart-title').innerText(), /by date — 4 points/);
      await sleep(500);
      const box = await chart.locator('.chart-canvas').boundingBox(), seen = new Set();
      for (let i = 1; i < 120; i++) { // sweep the pointer: the corner readout names the point under it
        await page().mouse.move(box.x + box.width * i / 120, box.y + box.height / 2); await sleep(30);
        const t = (await chart.locator('.chart-readout:not([hidden])').allInnerTexts()).join('').replace(/\s+/g, ' ').trim();
        if (t) seen.add(t);
      }
      assert.deepEqual([...seen], ['2 Jan 2024 value: 1.5', '15 Mar 2024 value: -2.25', '1 Jul 2024 value: 100.5', '31 Dec 2024 value: 4']);
      await unchanged(file, before);
    });
    await step('DR-23 million-point plot: buckets keep extremes and end points; zoom returns the exact source points', async () => {
      const file = await copy('million.parquet', 'reduced.parquet'), before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select t, v from "reduced"'); await frame.locator('#plot-axis').selectOption({ label: 't' }).catch(() => {});
      const chart = await plot(frame, 'v');
      await waitFor('reduced title', async () => (await chart.locator('.chart-title').innerText()).includes('reduced'));
      // The chart draws what the host posts, so the posted rows are what is checked.
      await chart.evaluate(() => { window.dfvRanges = []; window.addEventListener('message', e => { if (e.data?.command === 'chartRange') window.dfvRanges.push(e.data); }); });
      const reply = async (what, act, ok) => {
        const n = await chart.evaluate(() => window.dfvRanges.length); await act();
        return waitFor(`chart range: ${what}`, async () => { const [len, r] = await chart.evaluate(() => [window.dfvRanges.length, window.dfvRanges.at(-1)]); return len > n && ok(r) && r; })
          .catch(async e => { throw new Error(`${e.message}; replies since: ${JSON.stringify(await chart.evaluate(k => window.dfvRanges.slice(k).map(r => ({ rows: r.rows?.length, reducedFrom: r.reducedFrom, error: r.error })), n))}`); });
      };
      const box = await chart.locator('.chart-canvas').boundingBox(), y = box.y + box.height / 2;
      const brush = async (a, b) => { await page().mouse.move(box.x + box.width * a, y); await page().mouse.down(); await page().mouse.move(box.x + box.width * b, y, { steps: 8 }); await page().mouse.up(); };
      const want = ref(`import duckdb
p = sys.argv[1]
print(json.dumps(duckdb.sql(f"with k as (select min(t) lo, max(t) hi from '{p}') select min(t), avg(v), min(v), max(v) from '{p}', k "
    "group by least(1999, floor(cast(t - lo as double) * 2000 / cast(hi - lo as double))) order by 1").fetchall()))`, file);
      assert.equal(want.length, 2000); assert.equal(want[0][0], 0); assert.equal(Math.max(...want.map(r => r[3])), 9999);
      const exact = t => (t === 654321 ? 9999 : Math.sin(t / 5000));
      // A middle range, then both ends of the axis, released in the margin short of the pane divider (VS Code takes that one).
      for (const [from, to, first, last] of [[0.5, 0.54], [0.2, 0.015, 0], [0.88, 0.985, undefined, 999_999]]) {
        const r = await reply(`zoom ${from}-${to}`, () => brush(from, to), m => m.reducedFrom === undefined);
        const t = r.rows.map(row => Number(row[r.columns.indexOf('t')])), v = r.rows.map(row => Number(row[r.columns.indexOf('v')]));
        assert.ok(t.length > 2, `${t.length} points`);
        assert.equal(t.findIndex((x, i) => x !== t[0] + i), -1, 'every source point in the range, in order');
        assert.equal(v.findIndex((x, i) => Math.abs(x - exact(t[i])) > 1e-12), -1, 'exact source values');
        if (first !== undefined) assert.equal(t[0], first, 'first end point');
        if (last !== undefined) assert.equal(t.at(-1), last, 'last end point');
        const reduced = await reply(`reset after ${from}-${to}`, () => chart.locator('.chart-reset').click(), m => m.reducedFrom === 1_000_000);
        assert.equal(reduced.rows.length, want.length);
        assert.equal(reduced.rows.findIndex((row, i) => Number(row[0]) !== want[i][0] || Math.abs(Number(row[1]) - want[i][1]) > 1e-9 * Math.max(1, Math.abs(want[i][1]))
          || Number(row[2]) !== want[i][2] || Number(row[3]) !== want[i][3]), -1, 'bucket x, mean, min and max');
      }
      await unchanged(file, before);
    });

    // ------------------------------------------------------------------ B5
    await step('B5 Copy as LaTeX compiles and shows the grid values', async () => {
      const file = await copy('latex.csv'), before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select * from "latex" order by id');
      clipboard = execFileSync('pbpaste'); await frame.locator('#copy-latex').click(); await toast(/Copied 3 rows × 3 columns as LaTeX/);
      const tex = execFileSync('pbpaste', { env: { ...process.env, LANG: 'en_US.UTF-8', LC_CTYPE: 'en_US.UTF-8' } }).toString();
      const dir = path.join(root, 'tex'); await fs.mkdir(dir);
      await fs.writeFile(path.join(dir, 't.tex'), `\\documentclass{article}\n\\usepackage[T1]{fontenc}\\usepackage{lmodern}\n\\begin{document}\n${tex}\n\\end{document}\n`);
      execFileSync(PDFLATEX, ['-interaction=nonstopmode', '-halt-on-error', '-no-shell-escape', 't.tex'], { cwd: dir, stdio: 'pipe', timeout: 60000 });
      const text = execFileSync(PDFTOTEXT, ['-layout', path.join(dir, 't.pdf'), '-']).toString();
      const flat = text.replace(/\s+/g, ' ');
      for (const v of ['id', 'label', 'amount', '50% &', '#a {b}', 'plain', 'İstanbul', 'NULL', '10.5', '-3']) assert.ok(flat.replace(/[−–]/g, '-').includes(v), `${v} in ${flat}`);
      assert.match(tex, /\\begin\{tabular\}\{[|]*r[|]*l[|]*r/);
      await frame.locator('#range-input').fill('a2:B3'); await frame.locator('#copy-latex').click(); await toast(/Copied 2 rows × 2 columns as LaTeX \(A2:B3\)/);
      const part = execFileSync('pbpaste', { env: { ...process.env, LANG: 'en_US.UTF-8', LC_CTYPE: 'en_US.UTF-8' } }).toString();
      assert.ok(part.includes('id & label \\\\') && !part.includes('amount') && part.split('\n').filter(l => l.endsWith('\\\\')).length === 3, part);
      await unchanged(file, before);
      const big = await grid(await open(await copy('big.csv', 'big-latex.csv'))); await runSql(big, 'select * from "big-latex" limit 501');
      if (await big.locator('#copy-latex').isEnabled()) { await big.locator('#copy-latex').click(); await toast(/500/); }
      return flat.slice(0, 160);
    });

    // ------------------------------------------------------------------ DR-22: CSV text on screen and in the LaTeX export
    await step('DR-22 CSV with BOM, quoted line breaks, Unicode, duplicate headers and long integers', async () => {
      const file = path.join(ws, 'awkward.csv'), wide = '123456789012345678901234567890', huge = '1234567890123456789012345678901234567890123';
      await fs.writeFile(file, `\ufeffid,note,note,big,wide,huge\n1,"first\nsecond",İstanbul ğ,9007199254740993,${wide},${huge}\n2,"say ""hi"", ok",東京 é,-9223372036854775808,-5,7\n`);
      const before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select * from "awkward" order by id');
      assert.deepEqual(await frame.locator('#results thead th .th-label').allInnerTexts(), ['id', 'note', 'note_1', 'big', 'wide', 'huge']);
      const rows = [['1', 'first\nsecond', 'İstanbul ğ', '9,007,199,254,740,993', '123,456,789,012,345,678,901,234,567,890', huge],
        ['2', 'say "hi", ok', '東京 é', '-9,223,372,036,854,775,808', '-5', '7']];
      assert.deepEqual(await cells(frame), rows);
      clipboard ??= execFileSync('pbpaste'); await frame.locator('#copy-latex').click(); await toast(/Copied 2 rows × 6 columns as LaTeX/);
      const tex = execFileSync('pbpaste', { env: { ...process.env, LANG: 'en_US.UTF-8', LC_CTYPE: 'en_US.UTF-8' } }).toString();
      const out = tex.split('\n').filter(l => l.endsWith('\\\\'));
      assert.deepEqual(out, ['id & note & note\\_1 & big & wide & huge', ...rows.map(r => r.join(' & ').replace('\n', ' '))].map(l => `${l} \\\\`));
      await unchanged(file, before);
    });
    await step('DR-22 Turkish-locale CSV: decimal commas, dotted dates and leading zeros', async () => {
      const file = path.join(ws, 'turkish.csv');
      await fs.writeFile(file, 'Tarih;Tutar;Kod\n31.01.2024;1.794.446,52;007\n29.02.2024;-0,5;010\n');
      const before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select * from "turkish" order by "Kod"');
      assert.deepEqual(await frame.locator('#results thead th .th-label').allInnerTexts(), ['Tarih', 'Tutar', 'Kod']);
      assert.deepEqual(await cells(frame), [['2024-01-31', '1,794,446.52', '007'], ['2024-02-29', '-0.5', '010']]);
      await unchanged(file, before);
    });

    // ------------------------------------------------------------------ DR-24: runs with 1.0.12 or the candidate as DFV_VSIX
    const older = manifest.version.localeCompare('1.0.13', undefined, { numeric: true }) < 0;
    /** Every row of a DuckDB file's only table, compared with DuckDB's own Python reader; returns a digest to compare across versions. */
    const parity = async file => {
      const want = ref(`import duckdb
with duckdb.connect(sys.argv[1], read_only=True) as c:
    t = c.execute('show tables').fetchone()[0]; r = c.execute('select * from "%s" order by all' % t)
    print(json.dumps(dict(table=t, columns=[d[0] for d in r.description], rows=r.fetchall()), default=str))`, file);
      const norm = v => (v === null ? '' : typeof v === 'number' ? String(v) : /^-?(\d{1,3}(,\d{3})+|\d+)(\.\d+)?$/.test(v) ? String(Number(v.replaceAll(',', ''))) : v);
      const before = await sha(file), frame = await grid(await open(file)), results = frame.locator('#results'), got = new Map();
      await idle(frame); await runSql(frame, `select * from "${want.table}" order by all`);
      const columns = await results.locator('thead th .th-label').allInnerTexts();
      await results.evaluate(e => { e.scrollTop = 0; });
      await waitFor('every row read', async () => {
        for (const [r, row] of await results.evaluate(e => [...e.querySelectorAll('tbody tr')].map(tr => [...tr.querySelectorAll('td[data-r]')]).filter(t => t.length).map(t => [+t[0].dataset.r, t.map(td => td.textContent)]))) got.set(r, row);
        await results.evaluate(e => { e.scrollTop += e.clientHeight / 2; }); await sleep(30);
        return got.size >= want.rows.length;
      }, 60000);
      const rows = want.rows.map((_, i) => got.get(i).map(norm));
      assert.deepEqual(columns, want.columns); assert.equal(got.size, want.rows.length); want.rows.forEach((r, i) => assert.deepEqual(rows[i], r.map(norm), `row ${i}: ${JSON.stringify([rows[i], r.map(norm)])}`));
      await unchanged(file, before);
      return `${columns.join(',')}; ${rows.length} rows; sha256 ${crypto.createHash('sha256').update(JSON.stringify([columns, rows])).digest('hex')}`;
    };
    const historical = process.env.DFV_OLD_DUCKDB || path.join(os.homedir(), 'dfv-113.noindex/real/old.duckdb');
    await step('DR-24 historical DuckDB file: row parity digest (same line in both versions)', async () => {
      const file = path.join(ws, 'historical.duckdb'); await fs.copyFile(historical, file);
      return `${manifest.version}: ${await parity(file)}`;
    });
    const writerExport = () => macroWrite('export.duckdb', 'bars', `{'date': [dt.date(2015, 1, 1) + dt.timedelta(days=i) for i in range(300)], 'name': [f'row {i} İ' for i in range(300)], 'value': [None if i % 97 == 5 else i + 0.25 for i in range(300)]}`);
    await step('DR-24 current writer export opens in the candidate with row parity', async () => {
      if (older) return `SKIPPED on ${manifest.version}: this is the candidate's check`;
      return parity(writerExport());
    });
    await step('DR-24 older reader explains that it cannot open the current writer export', async () => {
      if (!older) return `SKIPPED on ${manifest.version}: run with DFV_VSIX set to the 1.0.12 package`;
      const file = writerExport(), before = await sha(file), known = new Set(frames()); launch(file);
      const said = await waitFor('a message', async () => {
        for (const f of frames()) if (!known.has(f) && await activeFrame(f)) { const t = (await f.locator('.error, #error').allInnerTexts()).join(' ').trim(); if (t) return t; }
        const t = (await toasts()).find(x => /export\.duckdb|version|storage/i.test(x)); if (t) return t;
        const other = await page().locator('.monaco-editor-pane-placeholder, .monaco-dialog-box').allInnerTexts(); if (other.length) return other[0];
      });
      assert.match(said, /newer|version|storage format/i, 'a compatibility message');
      await unchanged(file, before); return said.replace(/\s+/g, ' ').slice(0, 200);
    });

    // ------------------------------------------------------------------ B6
    const CALC = `import duckdb,pyarrow.ipc as i,pyarrow.feather as f,pyarrow as pa
p=sys.argv[1]
if p.endswith('.csv'): t=duckdb.sql(f"select * from read_csv('{p}')").arrow()
elif p.endswith('.parquet'): t=duckdb.sql(f"select * from '{p}'").arrow()
elif p.endswith('.arrows'): t=i.open_stream(p).read_all()
else: t=i.open_file(p).read_all()
t=t.read_all() if hasattr(t,'read_all') else t
print(json.dumps(dict(cols=t.column_names,data=t.to_pydict())))`;
    for (const ext of ['csv', 'parquet', 'feather', 'arrow', 'arrows']) await step(`B6 calculated column saved into ${ext}`, async () => {
      const file = await copy(`calc.${ext}`), before = await sha(file), frame = await grid(await open(file));
      await unlock(frame); await runSql(frame, 'select * from "calc"'); await derive(frame, 'price', 'total', 'price * qty');
      const t = page().locator('.notification-toast', { hasText: 'Save calculated columns' }); await t.waitFor();
      await t.locator('.monaco-button', { hasText: 'Save into file' }).click(); await toast(/were saved into the file/);
      const r = ref(CALC, file); assert.deepEqual(r.cols, ['id', 'price', 'total', 'qty']);
      assert.deepEqual(r.data, { id: [1, 2, 3], price: [2.5, 3, null], total: [10, 15, null], qty: [4, 5, 6] }); assert.notEqual(await sha(file), before);
      if (ext === 'csv') assert.equal(await fs.readFile(file, 'utf8'), 'id,price,total,qty\n1,2.5,10.0,4\n2,3,15.0,5\n3,,,6\n');
      const left = (await fs.readdir(ws)).filter(n => /calc/.test(n) && n.endsWith(`.${ext}`) === false && !/backup|bak/i.test(n)); return `workspace files ${(await fs.readdir(ws)).filter(n => n.includes(`.${ext}`))}${left.length ? ` other ${left}` : ''}`;
    });
    await step('B6 function info lists live SQL functions and restores expression', async () => {
      const file = await copy('calc.csv', 'calc-info.csv'), before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select * from "calc-info"');
      const at = (await frame.locator('#results thead th .th-label').allInnerTexts()).indexOf('price');
      await frame.locator('#results thead th').nth(at).locator('.th-derive-btn').click();
      await input('total', /Column name/);
      const widget = page().locator('.quick-input-widget');
      const box = widget.locator('input.input').first();
      await waitFor('expression input', async () => await box.isVisible() && (await widget.innerText()).includes('SQL expression'));
      await box.fill('price * ');
      await widget.getByRole('button', { name: 'Available SQL functions and examples' }).click();
      await waitFor('function picker', async () => await box.isVisible() && (await widget.innerText()).includes('Available SQL functions'));
      await box.fill('covar_samp');
      await waitFor('covariance result', async () => (await widget.innerText()).includes('covar_samp('));
      await page().keyboard.press('Escape');
      await waitFor('restored expression', async () => (await widget.innerText()).includes('SQL expression') && await box.inputValue() === 'price * ');
      await box.fill('price * qty'); await page().keyboard.press('Enter');
      await waitFor('generated SQL', async () => (await frame.locator('#editor .cm-content').innerText()).includes('total'));
      await frame.locator('#run-btn').click(); await idle(frame);
      assert.ok((await frame.locator('#results thead th .th-label').allInnerTexts()).includes('total'));
      await unchanged(file, before);
    });
    await step('B6 warned and discarded with Safe Mode on', async () => {
      const file = await copy('calc.csv', 'calcoff.csv'), before = await sha(file), frame = await grid(await open(file));
      await runSql(frame, 'select * from "calcoff"'); await derive(frame, 'price', 'total', 'price * qty');
      await toast(/only in this result[\s\S]*Safe Mode/); assert.deepEqual((await row(frame, 0)).map(Number), [1, 2.5, 10, 4]);
      await clearToasts(); await runSql(frame, 'select id from "calcoff"'); await toast(/were not saved and have been deleted/); await unchanged(file, before);
    });
    await step('B6 xlsx and filtered results refuse saving', async () => {
      const file = await copy('calc.csv', 'calcfilter.csv'), before = await sha(file), frame = await grid(await open(file));
      await unlock(frame); await runSql(frame, 'select * from "calcfilter" where id > 1'); await derive(frame, 'price', 'total', 'price * qty');
      await toast(/Only a column added to a whole table/); await unchanged(file, before);
      await closeAll(); await clearToasts();
      const book = await copy('sample.xlsx', 'calc.xlsx'), was = await sha(book), f2 = await grid(await open(book));
      await unlock(f2); await runSql(f2, 'select id, score from "Sheet1 · Table 1"'); await derive(f2, 'score', 'twice', 'score * 2'); await toast(/CSV, Parquet, Arrow and Feather files only/); await unchanged(book, was);
    });

    for (const ext of ['sqlite', 'duckdb']) await step(`Live hot/cold refresh from ${ext}`, async () => {
      const base = path.join(ws, `live-${ext}`);
      ref(`import duckdb, sqlite3
base = sys.argv[1]
with duckdb.connect(base + '.duckdb') as db:
    db.execute("create table bars (Date date, price double); insert into bars values ('2026-01-01', 10.25)")
db = sqlite3.connect(base + '.sqlite')
db.executescript("pragma journal_mode=WAL; create table bars (Date date, price double); insert into bars values ('2026-01-02', 20.25)")
db.close()
print('null')`, base);
      const frame = await grid(await open(`${base}.${ext}`));
      const startLive = async () => {
        await frame.locator('#mode-live-radio').check();
        await waitFor('live mode started', async () => (await frame.locator('#live-status').innerText()).includes('Live'));
      };
      const writePrice = price => ref(`import sqlite3
db = sqlite3.connect(sys.argv[1])
db.execute('update bars set price = ?', (float(sys.argv[2]),))
db.commit()
db.close()
print('null')`, `${base}.sqlite`, price);
      if (ext === 'sqlite') {
        await startLive();
        writePrice('21.25');
      }
      await frame.locator('.table-item[data-table="bars_combined"]').click();
      await waitFor('initial hot row', async () => (await row(frame, 1))[1] === (ext === 'sqlite' ? '21.25' : '20.25'));
      if (ext === 'duckdb') await startLive();
      writePrice('30.25');
      await waitFor('refreshed hot row', async () => (await row(frame, 1))[1] === '30.25');
      assert.deepEqual(await row(frame, 0), ['2026-01-01', '10.25', 'false']);
      assert.deepEqual(await row(frame, 1), ['2026-01-02', '30.25', 'true']);
    });

    // ------------------------------------------------------------------ DR-02..08: Live against the trading writer
    // The trading project's own write functions, lifted from its source by name: importing the package would load its
    // configuration (and keys). Only these definitions are executed.
    const ENGINE = process.env.DFV_TRADING_ENGINE || '/Users/macc/Desktop/Kod/Projects/Python/4th_year_bilkent/trading_project/engine';
    const WRITER = `import ast, contextlib, os, sys, time, logging, sqlite3, __future__
import duckdb, polars as pl
ENGINE, COLD, HOT = a
TABLE = 'bars_day'
logger = logging.getLogger('writer')
def _load(rel, *names):
    tree = ast.parse(open(os.path.join(ENGINE, rel), encoding='utf-8').read())
    body = [n for n in tree.body if getattr(n, 'name', None) in names or (isinstance(n, ast.Assign) and getattr(n.targets[0], 'id', None) in names)]
    assert len(body) == len(names), (rel, names)
    exec(compile(ast.Module(body, []), rel, 'exec', __future__.annotations.compiler_flag), globals())
_load('etl_compat/etl_values.py', '_quote_ident')
_load('etl_compat/etl_io.py', '_date_col', '_DUCKDB_BLOCK_SIZE', 'connect_duckdb')
_load('extractor.py', '_keep_last_per_key', '_polars_dtype_to_duckdb', 'append_to_duckdb', 'init_hot_sqlite', '_polars_dtype_to_sqlite', 'replace_hot_sqlite')
def bars(*rows):
    return pl.DataFrame(list(rows), schema={'Symbol': pl.String, 'Date': pl.String, 'Close': pl.Float64, 'Volume': pl.Int64}, orient='row')
def cold(aapl=101.25, msft=202.5, path=COLD):
    append_to_duckdb(bars(('AAPL', '2026-12-01', aapl, 10), ('MSFT', '2026-12-02', msft, 20)), path, TABLE)
def hot(aapl=111.75, msft=222.5, con=None):
    replace_hot_sqlite(bars(('AAPL', '2026-12-03', aapl, 30), ('MSFT', '2026-12-04', msft, 40)), HOT, TABLE, con=con)
def checkpoint():
    with contextlib.closing(sqlite3.connect(HOT, timeout=10.0)) as c:
        c.execute('pragma wal_checkpoint(truncate)')`;
    // One long-lived Python per writer, so a connection or a transaction can stay open between commands.
    const startWriter = async (coldFile, hotFile) => {
      const child = spawn(PY, ['-I', '-u', '-c', `import sys,json
g={'a':sys.argv[1:]}
for line in sys.stdin:
    try: exec(json.loads(line), g); print('"ok"', flush=True)
    except BaseException as e: print(json.dumps(repr(e)), flush=True)`, ENGINE, coldFile, hotFile], { stdio: ['pipe', 'pipe', 'inherit'] });
      const waiting = []; let buffer = '';
      child.stdout.on('data', d => { buffer += d; for (let i; (i = buffer.indexOf('\n')) >= 0; buffer = buffer.slice(i + 1)) waiting.shift()?.(JSON.parse(buffer.slice(0, i))); });
      child.on('exit', code => { for (const w of waiting.splice(0)) w(`writer exited ${code}`); });
      const run = code => new Promise((resolve, reject) => {
        waiting.push(r => r === 'ok' ? resolve() : reject(new Error(`writer: ${r}`))); child.stdin.write(`${JSON.stringify(code)}\n`);
      });
      const kill = () => child.kill('SIGKILL');
      try { await run(WRITER); } catch (e) { kill(); throw e; }
      return { run, kill };
    };
    /** A fresh writer pair (or one half of it) in the workspace; the writer is killed however `fn` ends. */
    const withPair = async (name, fn, make = 'cold()\ninit_hot_sqlite(HOT)\nhot()') => {
      const coldFile = path.join(ws, `${name}.duckdb`), hotFile = path.join(ws, `${name}.sqlite`), w = await startWriter(coldFile, hotFile);
      try { await w.run(make); return await fn({ coldFile, hotFile, w, file: side => side === 'sqlite' ? hotFile : coldFile }); }
      finally { w.kill(); }
    };
    const COLD_ROWS = (aapl = '101.25', msft = '202.5') => `AAPL|2026-12-01|${aapl}|10|false|MSFT|2026-12-02|${msft}|20|false`;
    const PAIR = (aapl = '111.75', msft = '222.5', c = COLD_ROWS()) => `${c}|AAPL|2026-12-03|${aapl}|30|true|MSFT|2026-12-04|${msft}|40|true`;
    const gridCells = async frame => (await frame.locator('#results td[data-r]').allTextContents()).map(s => s.trim()).join('|');
    const shows = (frame, want, ms) => waitFor(`grid ${want}`, async () => await gridCells(frame) === want, ms)
      .catch(async e => { throw new Error(`${e.message} / shown ${await gridCells(frame)} / ${await liveStatus(frame)}`); });
    const liveStatus = async frame => `${await frame.locator('#live-status').textContent()} ${await frame.locator('#live-status').getAttribute('title') ?? ''}`.trim();
    const tableItem = (frame, name) => frame.locator(`.table-item[data-table="${name}"]`);
    const goLive = async frame => {
      await frame.locator('#mode-live-radio').check();
      await waitFor('live mode started', async () => /updated|no live source/.test(await liveStatus(frame)));
    };
    const combined = async (file, live = true) => {
      const frame = await grid(await open(file)); await tableItem(frame, 'bars_day_combined').click(); await idle(frame);
      if (live) await goLive(frame);
      return frame;
    };
    /** Record every distinct grid from now on, so a value shown only briefly is still seen. */
    const watchGrid = frame => frame.evaluate(() => {
      window.__drObserver?.disconnect(); const seen = window.__drSeen = new Set();
      const snap = () => { const t = [...document.querySelectorAll('#results td[data-r]')].map(e => e.textContent.trim()).join('|'); if (t) seen.add(t); };
      window.__drObserver = new MutationObserver(snap); window.__drObserver.observe(document.body, { subtree: true, childList: true, characterData: true }); snap();
    });
    const seenGrids = frame => frame.evaluate(() => [...window.__drSeen]);
    const TICKS = 5000; // two Live intervals of 2 s and a margin: used only to show that nothing changes
    const walBytes = async file => (await fs.stat(`${file}-wal`).catch(() => ({ size: 0 }))).size;
    const HOT_READ = `import sqlite3
c = sqlite3.connect(sys.argv[1])
print(json.dumps(c.execute('select Symbol, Date, Close, Volume from bars_day order by Date').fetchall()))
c.close()`;

    for (const side of ['sqlite', 'duckdb']) await step(`DR-02 trading writer pair opened from ${side}`, () => withPair(`dr02-${side}`, async ({ coldFile, hotFile, w, file }) => {
      assert.equal((await fs.readFile(hotFile))[18], 2, 'the hot file is in WAL mode'); assert.equal(await walBytes(hotFile), 0, 'clean WAL at first open');
      const coldSha = await sha(coldFile), hotSha = await sha(hotFile), frame = await combined(file(side), false);
      await shows(frame, PAIR()); assert.equal(await walBytes(hotFile), 0); await unchanged(coldFile, coldSha); await unchanged(hotFile, hotSha);
      await goLive(frame); await w.run('con = sqlite3.connect(HOT, timeout=10.0)\nhot(112.5, 223.25, con)');
      assert.ok(await walBytes(hotFile) > 0, 'the commit is in the WAL of an open writer');
      await shows(frame, PAIR('112.5', '223.25'));
      assert.deepEqual(ref(HOT_READ, hotFile), [['AAPL', '2026-12-03', 112.5, 30], ['MSFT', '2026-12-04', 223.25, 40]]);
      await w.run('con.close()\ncheckpoint()'); assert.equal(await walBytes(hotFile), 0, 'checkpointed');
      await watchGrid(frame); await sleep(TICKS);
      assert.deepEqual(await seenGrids(frame), [PAIR('112.5', '223.25')]); assert.doesNotMatch(await liveStatus(frame), /stale/);
      await w.run('hot(113.5, 224.25)'); await shows(frame, PAIR('113.5', '224.25')); await unchanged(coldFile, coldSha);
    }));

    await step('DR-03 Live switch from the hot table to the combined view across commit and checkpoint', () => withPair('dr03', async ({ hotFile, w }) => {
      const hotRows = (a, m) => `AAPL|2026-12-03|${a}|30|MSFT|2026-12-04|${m}|40`;
      const frame = await grid(await open(hotFile)); await tableItem(frame, 'bars_day').click(); await idle(frame); await shows(frame, hotRows('111.75', '222.5'));
      await goLive(frame);
      const selected = async name => {
        await waitFor(`${name} selected`, async () => await tableItem(frame, name).getAttribute('aria-selected') === 'true');
        assert.equal(await frame.locator('.table-item[aria-selected="true"]').count(), 1); assert.ok(await frame.locator('#mode-live-radio').isChecked());
      };
      await w.run('con = sqlite3.connect(HOT, timeout=10.0)\nhot(115.5, 225.25, con)\ncon.close()\ncheckpoint()');
      await tableItem(frame, 'bars_day_combined').click(); // no wait: the reader has not ticked since the checkpoint
      await shows(frame, PAIR('115.5', '225.25')); await selected('bars_day_combined');
      await tableItem(frame, 'bars_day').click(); await shows(frame, hotRows('115.5', '225.25')); await selected('bars_day');
      const writing = w.run('for i in range(40):\n    hot(120.5 + i, 230.5 + i)\n    time.sleep(0.05)'); writing.catch(() => {});
      await tableItem(frame, 'bars_day_combined').click(); await writing; // the switch happens while commits keep arriving
      await shows(frame, PAIR('159.5', '269.5')); await selected('bars_day_combined');
      await waitFor('not stale', async () => !/stale/.test(await liveStatus(frame)));
    }));

    await step('DR-04 several commits between ticks converge and stay stable when idle', () => withPair('dr04', async ({ coldFile, w }) => {
      const frame = await combined(coldFile); await shows(frame, PAIR());
      await w.run('con = sqlite3.connect(HOT, timeout=10.0)\nfor i in range(5):\n    hot(130.5 + i, 240.5 + i, con)');
      await shows(frame, PAIR('134.5', '244.5'));
      await watchGrid(frame); await sleep(7000); assert.deepEqual(await seenGrids(frame), [PAIR('134.5', '244.5')], 'idle ticks');
      await w.run('hot(135.5, 244.5, con)'); await shows(frame, PAIR('135.5', '244.5')); // one value, same row count
      await watchGrid(frame); await sleep(TICKS); assert.deepEqual(await seenGrids(frame), [PAIR('135.5', '244.5')]);
      assert.doesNotMatch(await liveStatus(frame), /stale/);
    }));

    for (const side of ['sqlite', 'duckdb']) await step(`DR-05 sibling created after opening from ${side}`, () => withPair(`dr05a-${side}`, async ({ w, file }) => {
      const frame = await grid(await open(file(side))); await tableItem(frame, 'bars_day').click(); await idle(frame); await goLive(frame);
      assert.match(await liveStatus(frame), /no live source found/); assert.equal(await tableItem(frame, 'bars_day_combined').count(), 0);
      await w.run(side === 'sqlite' ? 'cold()' : 'init_hot_sqlite(HOT)\nhot()');
      // the sibling is re-checked every 30 s
      await waitFor('combined view listed once the sibling exists', async () => await tableItem(frame, 'bars_day_combined').count(), 45000);
      await tableItem(frame, 'bars_day_combined').click(); await shows(frame, PAIR());
      assert.doesNotMatch(await liveStatus(frame), /no live source|stale/);
    }, side === 'sqlite' ? 'init_hot_sqlite(HOT)\nhot()' : 'cold()'));

    for (const side of ['sqlite', 'duckdb']) await step(`DR-05 sibling replaced then removed, opened from ${side}`, () => withPair(`dr05b-${side}`, async ({ coldFile, hotFile, w, file }) => {
      const frame = await combined(file(side)); await shows(frame, PAIR());
      const sibling = side === 'sqlite' ? coldFile : hotFile;
      // A finished file renamed over the sibling.
      await w.run(side === 'sqlite' ? "cold(301.25, 402.5, COLD + '.new')\nos.replace(COLD + '.new', COLD)"
        : "keep = HOT\nHOT = keep + '.new'\ninit_hot_sqlite(HOT)\nhot(311.75, 422.5)\nos.replace(HOT, keep)\nHOT = keep");
      const replaced = side === 'sqlite' ? PAIR('111.75', '222.5', COLD_ROWS('301.25', '402.5')) : PAIR('311.75', '422.5');
      await shows(frame, replaced, 45000);
      for (const f of [sibling, `${sibling}-wal`, `${sibling}-shm`]) await fs.rm(f, { force: true });
      const said = await waitFor('the missing source reported', async () => {
        const text = [await liveStatus(frame), await frame.locator('#results').innerText(), ...await toasts()].join(' | ');
        return /missing|not found|no longer|no live source|sibling/i.test(text) && text;
      }, 45000).catch(async e => { throw new Error(`${e.message} / status "${await liveStatus(frame)}" / grid ${await gridCells(frame)}`); });
      return said.replace(/\s+/g, ' ').slice(0, 160);
    }));

    for (const side of ['sqlite', 'duckdb']) await step(`DR-06 cold DuckDB replaced by rename during Live, opened from ${side}`, () => withPair(`dr06-${side}`, async ({ coldFile, w, file }) => {
      const frame = await combined(file(side)); await shows(frame, PAIR()); await watchGrid(frame);
      const next = PAIR('116.5', '226.25', COLD_ROWS('301.25', '402.5'));
      await w.run("hot(116.5, 226.25)\ncold(301.25, 402.5, COLD + '.new')\nos.replace(COLD + '.new', COLD)");
      await shows(frame, next); await sleep(TICKS); await shows(frame, next, 1000);
      // Only the old grid, the hot commit over the old cold rows, or the final grid: never a mix or a partial one.
      for (const g of await seenGrids(frame)) assert.ok([PAIR(), PAIR('116.5', '226.25'), next].includes(g), `unexpected grid ${g}`);
      assert.deepEqual(ref(`import duckdb
with duckdb.connect(sys.argv[1], read_only=True) as c: print(json.dumps(c.execute('select Symbol, Date, Close from bars_day order by Date').fetchall()))`, coldFile),
      [['AAPL', '2026-12-01', 301.25], ['MSFT', '2026-12-02', 402.5]]);
    }));

    for (const side of ['sqlite', 'duckdb']) await step(`DR-07 held transaction rolled back then committed, opened from ${side}`, () => withPair(`dr07-${side}`, async ({ hotFile, w, file }) => {
      const frame = await combined(file(side)); await shows(frame, PAIR()); await watchGrid(frame);
      // A one-page cache spills the uncommitted pages into the WAL, where a reader could wrongly pick them up.
      await w.run("con = sqlite3.connect(HOT, timeout=10.0, isolation_level=None)\ncon.execute('pragma cache_size=1')");
      const hold = async add => {
        await w.run(`con.execute('begin immediate')\ncon.execute('update bars_day set Close = Close + ${add}')\nfor i in range(50):\n    con.execute('insert into noise values (randomblob(8000))')`);
        assert.ok(await walBytes(hotFile) > 100000, 'uncommitted pages reached the WAL'); await sleep(TICKS);
        assert.deepEqual(await seenGrids(frame), [PAIR()], 'held transaction');
      };
      await hold(500); await w.run("con.execute('rollback')"); await sleep(TICKS);
      assert.deepEqual(await seenGrids(frame), [PAIR()], 'after rollback');
      await hold(600); await w.run("con.execute('commit')"); await shows(frame, PAIR('711.75', '822.5'));
      assert.deepEqual(await seenGrids(frame), [PAIR(), PAIR('711.75', '822.5')]);
      await waitFor('not stale', async () => !/stale/.test(await liveStatus(frame)));
    }, "cold()\ninit_hot_sqlite(HOT)\nhot()\nwith contextlib.closing(sqlite3.connect(HOT)) as c:\n    c.execute('create table noise(b blob)')"));

    await step('DR-08 toggling Live, switching files and closing the tab during refresh', () => withPair('dr08', ({ hotFile, w }) => withPair('dr08other', async other => {
      const hotRows = (a, m) => `AAPL|2026-12-03|${a}|30|MSFT|2026-12-04|${m}|40`;
      const frame = await grid(await open(hotFile)); await unlock(frame); await runSql(frame, 'select * from "bars_day"'); await shows(frame, hotRows('111.75', '222.5'));
      const saveButtons = async () => {
        await cell(frame, 0, 2).dblclick(); await frame.locator('.cell-inspector-panel').waitFor();
        const n = await frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ }).count();
        await frame.locator('.cell-inspector-close').click(); return n;
      };
      assert.equal(await saveButtons(), 1, 'editable before Live');
      await goLive(frame); assert.equal(await frame.locator('#safe-mode-label').isVisible(), false);
      const before = await sha(hotFile); assert.equal(await saveButtons(), 0, 'read-only while Live'); await unchanged(hotFile, before);
      for (let i = 0; i < 5; i++) { await frame.locator('#mode-static-radio').check(); await frame.locator('#mode-live-radio').check(); }
      await sleep(1000); assert.ok(await frame.locator('#mode-live-radio').isChecked());
      await w.run('hot(141.5, 251.5)'); await shows(frame, hotRows('141.5', '251.5'));
      // switch to another file while the first keeps ticking
      let writing = w.run('for i in range(80):\n    hot(150.5 + i, 260.5 + i)\n    time.sleep(0.05)'); writing.catch(() => {});
      const second = await combined(other.hotFile, false); await watchGrid(second); await sleep(TICKS); await writing;
      assert.deepEqual(await seenGrids(second), [PAIR()], 'the other file never shows the first file\'s ticks');
      launch(hotFile); await shows(frame, hotRows('229.5', '339.5'));
      // off: the write policy is back and nothing arrives any more
      await frame.locator('#mode-static-radio').check();
      await waitFor('safe mode control back', async () => frame.locator('#safe-mode-label').isVisible()); await idle(frame);
      await runSql(frame, 'select * from "bars_day"'); await shows(frame, hotRows('229.5', '339.5')); assert.equal(await saveButtons(), 1, 'editable again after Live');
      await watchGrid(frame); await w.run('hot(142.5, 252.5)'); await sleep(TICKS);
      assert.deepEqual(await seenGrids(frame), [hotRows('229.5', '339.5')], 'no late update after Live is off');
      // close the tab while ticks are running
      await goLive(frame); await shows(frame, hotRows('142.5', '252.5'));
      writing = w.run('for i in range(80):\n    hot(250.5 + i, 360.5 + i)\n    time.sleep(0.05)'); writing.catch(() => {});
      await sleep(1500); await closeAll(); await writing;
      await waitFor('table workers gone after close', async () => !workers('dfv-table').length, 20000);
      assert.deepEqual((await toasts()).filter(t => /error|fail|could not/i.test(t)), []);
      const again = await grid(await open(hotFile)); await runSql(again, 'select * from "bars_day"'); await shows(again, hotRows('329.5', '439.5'));
      assert.ok(await again.locator('#mode-static-radio').isChecked());
    })));

    await step('DR-08 Live switched off while it is still starting stays off', () => withPair('dr08race', async ({ hotFile, w }) => {
      const hotRows = (a, m) => `AAPL|2026-12-03|${a}|30|MSFT|2026-12-04|${m}|40`;
      const frame = await grid(await open(hotFile)); await unlock(frame); await runSql(frame, 'select * from "bars_day"'); await shows(frame, hotRows('111.75', '222.5'));
      // Both clicks in one turn, so the host gets "off" while "on" is still reopening the reader.
      await frame.evaluate(() => { document.getElementById('mode-live-radio').click(); document.getElementById('mode-static-radio').click(); });
      await sleep(TICKS); assert.ok(await frame.locator('#mode-static-radio').isChecked()); assert.equal((await liveStatus(frame)), '');
      await runSql(frame, 'select * from "bars_day"'); await shows(frame, hotRows('111.75', '222.5'));
      await cell(frame, 0, 2).dblclick(); await frame.locator('.cell-inspector-panel').waitFor();
      assert.equal(await frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ }).count(), 1, 'write policy restored');
      await frame.locator('.cell-inspector-close').click();
      await watchGrid(frame); await w.run('hot(142.5, 252.5)'); await sleep(TICKS);
      assert.deepEqual(await seenGrids(frame), [hotRows('111.75', '222.5')], 'no update in Static');
      await closeAll(); const again = await grid(await open(hotFile)); await runSql(again, 'select * from "bars_day"'); await shows(again, hotRows('142.5', '252.5'));
    }));

    // ------------------------------------------------------------------ writers: cell edits read back, stale source, truncated file, worker kill
    const EDIT = { csv: ['sample', 'name'], parquet: ['sample', 'name'], arrow: ['sample', 'name'], arrows: ['sample', 'name'], feather: ['sample', 'name'], duckdb: ['items', 'name'], sqlite: ['items', 'name'], xlsx: ['Sheet1', 'name'] };
    const READ = `import pandas as pd,duckdb,sqlite3,pyarrow.ipc as i
p=sys.argv[1]; e=p.rsplit('.',1)[1]
d={'csv':lambda:pd.read_csv(p),'parquet':lambda:pd.read_parquet(p),'arrow':lambda:i.open_file(p).read_pandas(),'feather':lambda:i.open_file(p).read_pandas(),'arrows':lambda:i.open_stream(p).read_pandas(),
'duckdb':lambda:duckdb.connect(p,read_only=True).sql('select * from items').df(),'sqlite':lambda:pd.read_sql('select * from items',sqlite3.connect(p)),'xlsx':lambda:pd.read_excel(p)}[e]()
print(json.dumps(d[['id','name','score']].values.tolist()))`;
    const source = async ext => ext === 'csv' ? (await fs.writeFile(path.join(fx, 'sample.csv'), 'id,name,score\n1,alpha,10.5\n2,beta,20.25\n3,gamma,30\n'), 'sample.csv') : `sample.${ext}`;
    for (const [ext, [table, column]] of Object.entries(EDIT)) {
      await step(`W ${ext} cell edit reads back`, async () => {
        const file = await copy(await source(ext), `w.${ext}`), frame = await grid(await open(file)); await unlock(frame);
        const t = table === 'sample' ? 'w' : table; await runSql(frame, ext === 'xlsx' ? `select * from "Sheet1"` : `select * from "${t}"`);
        const at = ext === 'xlsx' ? 1 : (await frame.locator('#results thead th .th-label').allInnerTexts()).indexOf(column);
        await waitFor('beta cell', async () => (await frame.locator('#results td[data-r]').allInnerTexts()).some(s => s.trim() === 'beta'));
        const hit = frame.locator('#results td[data-r]', { hasText: /^beta$/ }).first(); const r = +(await hit.getAttribute('data-r')), c = +(await hit.getAttribute('data-c')); assert.ok(at < 0 || c >= 0);
        await edit(frame, r, c, 'BETA İ'); const s = await editStatus(frame);
        assert.deepEqual(ref(READ, file), [[1, 'alpha', 10.5], [2, 'BETA İ', 20.25], [3, 'gamma', 30]], `edit status: ${s}`);
        await waitFor('grid shows the edit', async () => (await cell(frame, r, c).innerText()).trim() === 'BETA İ'); await edit(frame, r, c + 1, '21.5'); const n = await editStatus(frame);
        assert.deepEqual(ref(READ, file), [[1, 'alpha', 10.5], [2, 'BETA İ', 21.5], [3, 'gamma', 30]], `numeric edit status: ${n}`);
        await closeAll();
        const reopened = await grid(await open(file));
        const reopenedTable = ext === 'xlsx' ? 'Sheet1 · Table 1' : t;
        await runSql(reopened, `select name from "${reopenedTable}" where id = 2 and score = 21.5`);
        await waitFor('reopened file has the saved row', async () => (await cell(reopened, 0, 0).innerText()).trim() === 'BETA İ');
        return `${s} / ${n}`.slice(0, 80);
      });
      await step(`W ${ext} stale source refuses and keeps the other writer's bytes`, async () => {
        const name = `stale.${ext}`, file = await copy(await source(ext), name), frame = await grid(await open(file)); await unlock(frame);
        await runSql(frame, `select * from "${ext === 'xlsx' ? 'Sheet1' : table === 'sample' ? 'stale' : table}"`);
        const hit = frame.locator('#results td[data-r]', { hasText: /^beta$/ }).first(); await hit.waitFor(); const r = +(await hit.getAttribute('data-r')), c = +(await hit.getAttribute('data-c'));
        await cell(frame, r, c).dblclick(); await frame.locator('.cell-inspector-panel .cm-content').click(); await page().keyboard.press('Meta+A'); await page().keyboard.insertText('LOST');
        // Another program rewrites the row being edited.
        ref(`import pandas as pd,duckdb,sqlite3,pyarrow as pa,pyarrow.ipc as i
p=sys.argv[1]; e=p.rsplit('.',1)[1]; d=pd.DataFrame({'id':[1,2,3],'name':['alpha','other','gamma'],'score':[10.5,20.25,30.0]}); t=pa.Table.from_pandas(d)
def arrow(new):
    with new(p,t.schema) as w: w.write_table(t)
{'csv':lambda:d.to_csv(p,index=False),'parquet':lambda:d.to_parquet(p),'xlsx':lambda:d.to_excel(p,index=False),'arrow':lambda:arrow(i.new_file),'feather':lambda:arrow(i.new_file),'arrows':lambda:arrow(i.new_stream),
'sqlite':lambda:(lambda c:(c.execute("update items set name='other' where id=2"),c.commit(),c.close()))(sqlite3.connect(p)),
'duckdb':lambda:(__import__('os').remove(p),(lambda c:(c.register('df',d),c.execute(f"attach '{p}' as o (storage_version 'v1.4.0')"),c.execute('create table o.items as select * from df'),c.close()))(duckdb.connect()))}[e]()
print(1)`, file);
        const before = await sha(file); await frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ }).click({ timeout: 5000 }).catch(() => {});
        await sleep(3000); const s = await frame.locator('.cell-inspector-status').innerText().catch(() => 'editor closed by the reload');
        assert.deepEqual(ref(READ, file)[1], [2, 'other', 20.25], `status: ${s}`); if (ext !== 'sqlite') assert.equal(await sha(file), before); return s.slice(0, 140);
      });
    }
    for (const ext of ['csv', 'sqlite']) await step(`W ${ext} filtered and sorted edit updates only the selected source row`, async () => {
      const file = await copy(await source(ext), `filtered.${ext}`);
      const frame = await grid(await open(file));
      const table = ext === 'csv' ? 'filtered' : 'items';
      await unlock(frame);
      await runSql(frame, `select * from "${table}" where id >= 2 order by id desc`);
      await waitFor('filtered rows in descending order', async () =>
        (await cell(frame, 0, 1).innerText()).trim() === 'gamma' &&
        (await cell(frame, 1, 1).innerText()).trim() === 'beta');
      await edit(frame, 0, 2, '31.5');
      const status = await editStatus(frame);
      const rows = ref(READ, file).sort(([a], [b]) => a - b);
      assert.deepEqual(rows, [[1, 'alpha', 10.5], [2, 'beta', 20.25], [3, 'gamma', 31.5]], `edit status: ${status}`);
    });
    for (const name of ['sample.parquet', 'sample.arrow', 'sample.feather', 'sample.duckdb', 'sample.sqlite', 'sample.xlsx', 'sample.xlsb', 'sample.ods', 'sample.xls', 'locked.xlsx', 'sample.dta', 'native_v73.mat'])
      await step(`T truncated ${name} refuses and is not written`, async () => {
        const src = name.endsWith('.mat') ? here(`../../native/crates/mat/tests/fixtures/${name}`) : path.join(fx, name), bytes = await fs.readFile(src), file = path.join(ws, `cut-${name}`);
        await fs.writeFile(file, bytes.subarray(0, Math.floor(bytes.length * 0.6))); const before = await sha(file), known = new Set(frames()); launch(file);
        const said = await waitFor('a refusal', async () => {
          const t = (await toasts()).find(x => x.includes(`cut-${name}`) || /error|could not|cannot|corrupt|invalid|truncat/i.test(x)); if (t) return t;
          for (const f of frames()) if (!known.has(f) && await activeFrame(f)) { const b = (await f.locator('.error, #error').allInnerTexts()).join(' ').trim(); if (b) return b; }
          const pane = await page().locator('.monaco-editor-pane-placeholder').allInnerTexts(); if (pane.length) return pane[0];
          const box = page().locator('.monaco-dialog-box'); if (await box.count()) return box.innerText();
        }, 30000);
        await sleep(2500); // an older toast may have matched
        for (const f of frames()) if (!known.has(f) && await activeFrame(f)) assert.equal(await f.locator('#results td[data-r]').count(), 0, 'no rows served');
        await unchanged(file, before);
        return said.replace(/\s+/g, ' ').slice(0, 140) + ' | toasts: ' + (await toasts()).join(' / ').replace(/\s+/g, ' ').slice(0, 200);
      });
    await step('no staging, lock or recovery files left beside the sources', async () => {
      const left = (await fs.readdir(ws)).filter(n => /\.lock$|\.tmp|stage|^\.(?!dfv-table-lock-)/.test(n)); assert.deepEqual(left, []);
    });
    for (const delay of [0, 300, 1200]) await step(`K worker killed ${delay} ms into a calculated-column save leaves the old or the complete new file`, async () => {
      const file = await copy('bigsave.csv', `kill${delay}.csv`), before = await sha(file), frame = await grid(await open(file));
      await unlock(frame); await runSql(frame, `select * from "kill${delay}"`); await derive(frame, 'price', 'total', 'price * 2');
      const t = page().locator('.notification-toast', { hasText: 'Save calculated columns' }); await t.waitFor(); const files = new Set(await fs.readdir(ws));
      const pid = workers('dfv-table')[0].pid; await t.locator('.monaco-button', { hasText: 'Save into file' }).click(); await sleep(delay); process.kill(pid, 'SIGKILL');
      const said = await toast(/were not saved|were saved/, 40000), now = await sha(file);
      const n = ref(`import duckdb
print(json.dumps(duckdb.sql(f"select count(*), count(distinct id) from read_csv('{sys.argv[1]}')").fetchall()[0]))`, file);
      assert.deepEqual(n, [1500000, 1500000]); assert.equal(now === before, /were not saved/.test(said), 'the message matches the bytes');
      // The dead worker's lock must not block the next save.
      await clearToasts(); await closeAll(); const again = await grid(await open(file)); await unlock(again); await runSql(again, `select * from "kill${delay}"`); await derive(again, 'price', 'retry', 'price * 3');
      const t2 = page().locator('.notification-toast', { hasText: 'Save calculated columns' }); await t2.waitFor(); await t2.locator('.monaco-button', { hasText: 'Save into file' }).click(); await toast(/were saved into the file|were not saved/, 60000).then(x => assert.match(x, /were saved/));
      return `${now === before ? 'old bytes kept' : 'new file complete'}; new names ${JSON.stringify((await fs.readdir(ws)).filter(x => !files.has(x)))}; ${said.replace(/\s+/g, ' ').slice(0, 140)}`;
    });
    await step('K worker killed before a workbook save refuses and keeps bytes', async () => {
      const file = await copy('sample.xlsx', 'kill.xlsx'), before = await sha(file), frame = await grid(await open(file)); await unlock(frame);
      await runSql(frame, 'select * from "Sheet1"'); const hit = frame.locator('#results td[data-r]', { hasText: /^beta$/ }).first(); await hit.waitFor();
      const r = +(await hit.getAttribute('data-r')), c = +(await hit.getAttribute('data-c')); for (const w of workers('dfv-table')) process.kill(w.pid, 'SIGKILL');
      await edit(frame, r, c, 'X'); const s = await editStatus(frame);
      if (await sha(file) === before) return `refused: ${s.slice(0, 120)}`;
      assert.equal(ref(READ, file)[1][1], 'X'); return `a new worker completed the edit: ${s.slice(0, 80)}`;
    });

    // ------------------------------------------------------------------ DR-09..DR-16: save, reopen, data integrity
    const ROWS_OF = `import csv,sqlite3
p=sys.argv[1]
if p.endswith('.csv'):
    print(json.dumps([[int(r['id']),r['name'],float(r['score'])] for r in csv.DictReader(open(p,encoding='utf-8'))]))
else:
    print(json.dumps(sqlite3.connect(p).execute('select id,name,score from items order by id').fetchall()))`;
    for (const ext of ['csv', 'sqlite']) await step(`DR-09 ${ext} sorted and filtered edit with two similar rows changes only the selected row`, async () => {
      const file = path.join(ws, `dr09.${ext}`), table = ext === 'csv' ? 'dr09' : 'items';
      if (ext === 'csv') await fs.writeFile(file, 'id,name,score\n1,alpha,10.5\n2,beta,20.25\n3,beta,20.25\n4,delta,40.5\n');
      else ref(`import sqlite3
db=sqlite3.connect(sys.argv[1])
db.executescript("create table items(id integer primary key,name text,score real); insert into items values (1,'alpha',10.5),(2,'beta',20.25),(3,'beta',20.25),(4,'delta',40.5)")
db.close()
print(1)`, file);
      const frame = await grid(await open(file)); await unlock(frame);
      await runSql(frame, `select * from "${table}" where id > 1 order by id desc`);
      await waitFor('sorted rows', async () => (await row(frame, 0))[0] === '4' && (await row(frame, 1))[0] === '3' && (await row(frame, 2))[0] === '2');
      const expected = name => [[1, 'alpha', 10.5], [2, 'beta', 20.25], [3, name, 21.5], [4, 'delta', 40.5]];
      await edit(frame, 1, 2, '21.5'); let status = await editStatus(frame);
      assert.deepEqual(ref(ROWS_OF, file), expected('beta'), `numeric edit status: ${status}`);
      await waitFor('grid shows the number', async () => (await cell(frame, 1, 2).innerText()).trim() === '21.5');
      await edit(frame, 1, 1, 'BETA İ'); status = await editStatus(frame);
      assert.deepEqual(ref(ROWS_OF, file), expected('BETA İ'), `text edit status: ${status}`);
      await closeAll(); const again = await grid(await open(file));
      await runSql(again, `select id, score from "${table}" where name = 'BETA İ'`);
      await waitFor('reopened row', async () => (await row(again, 0)).join() === '3,21.5');
      assert.equal(await again.locator('#results td[data-r="1"]').count(), 0, 'only one row was renamed');
    });
    for (const ext of ['csv', 'sqlite']) await step(`DR-09 ${ext} edit of one of two fully duplicate rows is refused`, async () => {
      const file = path.join(ws, `dr09d.${ext}`), table = ext === 'csv' ? 'dr09d' : 'dups';
      if (ext === 'csv') await fs.writeFile(file, 'name,score\nbeta,20.25\nbeta,20.25\nother,1.5\n');
      else ref(`import sqlite3
db=sqlite3.connect(sys.argv[1])
db.executescript("create table dups(name text,score real); insert into dups values ('beta',20.25),('beta',20.25),('other',1.5)")
db.close()
print(1)`, file);
      const before = await sha(file), frame = await grid(await open(file)); await unlock(frame);
      await runSql(frame, `select * from "${table}" where score > 10 order by name`);
      await waitFor('both duplicates', async () => (await row(frame, 1))[0] === 'beta');
      await edit(frame, 1, 1, '99'); const status = await editStatus(frame);
      assert.match(status, /more than one .*row matches|identical/i); await unchanged(file, before);
    });

    // Two tabs on one file: VS Code allows one custom editor per URI, so the second tab reaches it through a linked folder.
    for (const ext of ['sqlite']) await step(`DR-10 ${ext} stale edit in a second tab is refused and the winner survives`, async () => {
      await settings({ 'workbench.editor.enablePreview': false });
      const dir = path.join(ws, `dr10-${ext}`), link = path.join(ws, `dr10-link-${ext}`); await fs.mkdir(dir); await fs.symlink(dir, link);
      const name = `two.${ext}`, file = await copy(await source(ext), path.join(`dr10-${ext}`, name)), table = ext === 'csv' ? 'two' : 'items';
      const beta = async frame => { const hit = frame.locator('#results td[data-r]', { hasText: /^beta$/ }).first(); await hit.waitFor(); return [+(await hit.getAttribute('data-r')), +(await hit.getAttribute('data-c'))]; };
      const stale = await grid(await open(path.join(link, name))); await unlock(stale); await runSql(stale, `select * from "${table}"`);
      const [r, c] = await beta(stale);
      await cell(stale, r, c).dblclick(); await stale.locator('.cell-inspector-panel .cm-content').click(); await page().keyboard.press('Meta+A'); await page().keyboard.insertText('LOSER');
      const winner = await grid(await open(file)); assert.equal(await page().locator('.tabs-container .tab').count(), 2, 'two tabs');
      await unlock(winner); await runSql(winner, `select * from "${table}"`);
      const [wr, wc] = await beta(winner); await edit(winner, wr, wc, 'WINNER'); await editStatus(winner);
      const expected = [[1, 'alpha', 10.5], [2, 'WINNER', 20.25], [3, 'gamma', 30]];
      assert.deepEqual(ref(READ, file), expected); const after = await sha(file);
      await page().locator('.tabs-container .tab').first().click(); await waitFor('first tab active', () => activeFrame(stale));
      await stale.locator('.cell-inspector-footer button', { hasText: /^Save$/ }).click();
      const status = await editStatus(stale); assert.notEqual(status, 'closed', 'the stale edit must be refused');
      await unchanged(file, after); assert.deepEqual(ref(READ, file), expected);
      await closeAll(); const again = await grid(await open(file)); await runSql(again, `select name from "${table}" where id = 2`);
      await waitFor('winning edit after reopen', async () => (await row(again, 0))[0] === 'WINNER');
      return status.slice(0, 140);
    });

    await step('DR-10 csv second tab on the same file is refused and the first can still save', async () => {
      await settings({ 'workbench.editor.enablePreview': false });
      const dir = path.join(ws, 'dr10-csv'), link = path.join(ws, 'dr10-link-csv'); await fs.mkdir(dir); await fs.symlink(dir, link);
      const file = await copy(await source('csv'), 'dr10-csv/two.csv'), before = await sha(file);
      const frame = await grid(await open(path.join(link, 'two.csv'))); await unlock(frame); await runSql(frame, 'select * from "two"');
      launch(file);
      const said = await waitFor('second tab refused', async () => [...await toasts(), ...await page().locator('.monaco-editor-pane-placeholder').allInnerTexts()].find(t => /already open|another (tab|window|process)|locked/i.test(t)));
      await unchanged(file, before); await page().keyboard.press('Meta+W'); await clearToasts();
      await waitFor('first tab active', () => activeFrame(frame)); await edit(frame, 1, 1, 'WINNER'); const status = await editStatus(frame);
      assert.deepEqual(ref(READ, file), [[1, 'alpha', 10.5], [2, 'WINNER', 20.25], [3, 'gamma', 30]], `edit status: ${status}`);
      return said.replace(/\s+/g, ' ').slice(0, 140);
    });

    for (const ext of ['parquet', 'duckdb', 'sqlite']) await step(`DR-11 ${ext} worker killed during a cell save leaves one complete version`, async () => {
      const file = path.join(ws, `dr11.${ext}`), table = ext === 'parquet' ? 'dr11' : 'items';
      ref(`import duckdb,sqlite3,pyarrow as pa,pyarrow.parquet as pq
p=sys.argv[1]; e=p.rsplit('.',1)[1]; n=500000
q="select i as id, 'row ' || i as name, i * 0.5 as score from range(500000) r(i)"
if e=='parquet': pq.write_table(pa.table({'id':list(range(n)),'name':['row %d'%i for i in range(n)],'score':[i*0.5 for i in range(n)]}),p)
elif e=='duckdb':
    c=duckdb.connect(); c.execute(f"attach '{p}' as o (storage_version 'v1.4.0')"); c.execute(f'create table o.items as {q}'); c.close()
else:
    c=sqlite3.connect(p); c.execute('create table items(id integer primary key,name text,score real)'); c.executemany('insert into items values (?,?,?)',((i,'row %d'%i,i*0.5) for i in range(n))); c.commit(); c.close()
print(1)`, file);
      const state = () => ref(`import duckdb,sqlite3
p=sys.argv[1]; e=p.rsplit('.',1)[1]
q="select count(*), count(*) filter (where name='EDITED'), min(id) filter (where name='EDITED') from "
if e=='sqlite': r=sqlite3.connect(p).execute(q+'items').fetchone()
elif e=='duckdb': r=duckdb.connect(p,read_only=True).execute(q+'items').fetchone()
else: r=duckdb.connect().execute(q+f"read_parquet('{p}')").fetchone()
print(json.dumps(r))`, file);
      const OLD = [500000, 0, null], NEW = [500000, 1, 250000];
      const stray = async () => (await fs.readdir(ws)).filter(n => /^\.dfv-table-(?!lock-).*\.tmp$|^dr11\..*(-journal|\.wal)$/.test(n));
      const target = async () => {
        const frame = await grid(await open(file)); await unlock(frame); await runSql(frame, `select * from "${table}" where id = 250000`);
        await waitFor('target row', async () => (await row(frame, 0))[0] === '250,000'); return frame;
      };
      const before = await sha(file), known = new Set(await stray()), frame = await target();
      const [worker] = workers('dfv-table'); assert.ok(worker, 'table worker');
      await edit(frame, 0, 1, 'EDITED'); await sleep(100); process.kill(worker.pid, 'SIGKILL');
      const status = await editStatus(frame), seen = state(), old = seen[1] === 0;
      assert.deepEqual(seen, old ? OLD : NEW, `edit status: ${status}`);
      if (old) { assert.notEqual(status, 'closed', 'a lost save must not look saved'); if (ext !== 'sqlite') await unchanged(file, before); }
      await closeAll(); await clearToasts(); const again = await target();
      if (old) { await edit(again, 0, 1, 'EDITED'); assert.equal(await editStatus(again), 'closed', 'retry saves'); }
      else await waitFor('saved row after reopen', async () => (await row(again, 0))[1] === 'EDITED');
      assert.deepEqual(state(), NEW, 'applied exactly once');
      // Publication allows at most one staging file from a writer killed before its rename.
      const left = (await stray()).filter(n => !known.has(n)); assert.ok(left.length <= 1 && left.every(n => n.endsWith('.tmp')), `abandoned: ${left}`);
      return `${old ? 'old kept' : 'new complete'}; staging left ${JSON.stringify(left)}; ${status.slice(0, 100)}`;
    });

    for (const ext of ['csv', 'sqlite']) await step(`DR-12 ${ext} read-only file refuses an edit`, async () => {
      const file = await copy(await source(ext), `dr12ro.${ext}`), before = await sha(file); await fs.chmod(file, 0o444);
      try {
        const frame = await grid(await open(file)); await frame.locator('#safe-mode-check').uncheck({ timeout: 5000 }).catch(() => {}); await sleep(1500);
        await runSql(frame, `select * from "${ext === 'csv' ? 'dr12ro' : 'items'}"`);
        await cell(frame, 1, 1).dblclick(); await frame.locator('.cell-inspector-panel').waitFor();
        const save = frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ });
        let said = 'no Save control';
        if (await save.count()) {
          await frame.locator('.cell-inspector-panel .cm-content').click(); await page().keyboard.press('Meta+A'); await page().keyboard.insertText('LOST'); await save.click();
          said = await editStatus(frame); assert.notEqual(said, 'closed', 'a read-only file must refuse the edit');
        }
        await unchanged(file, before); return said.slice(0, 140);
      } finally { await fs.chmod(file, 0o644); }
    });
    for (const ext of ['csv', 'sqlite']) await step(`DR-12 ${ext} Safe Mode refuses, then edit, backup and restore`, async () => {
      const file = await copy(await source(ext), `dr12s.${ext}`), before = await sha(file), original = ref(READ, file);
      const table = ext === 'csv' ? 'dr12s' : 'items';
      const frame = await grid(await open(file)); await runSql(frame, `select * from "${table}"`);
      await cell(frame, 1, 1).dblclick(); const panel = frame.locator('.cell-inspector-panel'); await panel.waitFor();
      assert.match(await panel.innerText(), /uncheck Safe Mode to edit/);
      assert.equal(await frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ }).count(), 0); await unchanged(file, before);
      await frame.locator('.cell-inspector-close').click(); await unlock(frame);
      const backups = (await fs.readdir(ws)).filter(n => n.startsWith('dr12s.backup-') && n.endsWith(`.${ext}`)); assert.equal(backups.length, 1, `backups ${backups}`);
      const backup = path.join(ws, backups[0]); if (ext === 'csv') assert.equal(await sha(backup), before); assert.deepEqual(ref(READ, backup), original);
      const kept = await sha(backup);
      await edit(frame, 1, 1, 'changed'); const status = await editStatus(frame);
      assert.deepEqual(ref(READ, file), [[1, 'alpha', 10.5], [2, 'changed', 20.25], [3, 'gamma', 30]], `edit status: ${status}`);
      assert.equal(await sha(backup), kept, 'the edit left the backup alone');
      await closeAll(); await fs.copyFile(backup, file); assert.equal(await sha(file), ext === 'csv' ? before : kept, 'restored bytes');
      const again = await grid(await open(file)); await runSql(again, `select name from "${table}" where id = 2`);
      await waitFor('restored row', async () => (await row(again, 0))[0] === 'beta'); assert.deepEqual(ref(READ, file), original);
      await fs.rm(backup);
    });

    // DR-13 records today's limitation: flip the assertions when qualified names become editable.
    for (const ext of ['sqlite', 'duckdb']) await step(`DR-13 ${ext} qualified name from the Query table list is view-only`, async () => {
      const file = await copy(`sample.${ext}`, `dr13.${ext}`), before = await sha(file), frame = await grid(await open(file)); await unlock(frame);
      await waitFor('items target', async () => await frame.locator('#query-target option', { hasText: /^items$/ }).count());
      await frame.locator('#query-target').selectOption({ label: 'items' });
      await waitFor('qualified SQL', async () => /FROM\s+"[^"]+"\."main"\."items"/.test(await frame.locator('#editor .cm-content').innerText()));
      await frame.locator('#run-btn').click(); await sleep(400); await idle(frame);
      const save = frame.locator('.cell-inspector-footer button', { hasText: /^Save$/ }), panel = frame.locator('.cell-inspector-panel');
      await waitFor('rows', async () => (await row(frame, 1))[1] === 'beta');
      await cell(frame, 1, 1).dblclick(); await panel.waitFor();
      assert.match(await panel.innerText(), /isn't a plain single-table SELECT/); assert.equal(await save.count(), 0);
      await frame.locator('.cell-inspector-close').click(); await unchanged(file, before);
      await runSql(frame, 'select * from "items"'); await cell(frame, 1, 1).dblclick(); await panel.waitFor();
      assert.equal(await save.count(), 1, 'the unqualified name stays editable'); await unchanged(file, before);
    });

    // Column order is compared by name, type and value; the accepted IEEE 754 relabel of float statistics order is not data.
    const TYPED = `import duckdb,pyarrow.parquet as pq,pyarrow.ipc as i
p=sys.argv[1]; e=p.rsplit('.',1)[1]
t=pq.read_table(p) if e=='parquet' else (i.open_stream(p) if e=='arrows' else i.open_file(p)).read_all()
c=duckdb.connect(); r=c.sql(f"select * from read_parquet('{p}')") if e=='parquet' else c.from_arrow(t)
print(json.dumps({'schema':[[f.name,str(f.type)] for f in t.schema],'rows':[[repr(v) for v in x.values()] for x in t.to_pylist()],
'duckTypes':[str(x) for x in r.types],'duck':[[repr(v) for v in x] for x in r.fetchall()]}))`;
    for (const ext of ['parquet', 'arrow', 'feather', 'arrows']) await step(`DR-14 ${ext} ordinary edit keeps every other value and type`, async () => {
      const file = await copy(`typed.${ext}`, `dr14.${ext}`), was = ref(TYPED, file), frame = await grid(await open(file)); await unlock(frame);
      await runSql(frame, 'select * from "dr14"');
      const hit = frame.locator('#results td[data-r]', { hasText: /^beta$/ }).first(); await hit.waitFor();
      await edit(frame, +(await hit.getAttribute('data-r')), +(await hit.getAttribute('data-c')), 'BETA'); const status = await editStatus(frame);
      for (const rows of [was.rows, was.duck]) { assert.equal(rows[1][1], "'beta'"); rows[1][1] = "'BETA'"; }
      assert.deepEqual(ref(TYPED, file), was, `edit status: ${status}`);
    });

    await step('DR-15 workbook edit keeps formulas, validation, the hidden sheet and date cells', async () => {
      const file = await copy('dated.xlsx', 'dr15.xlsx'), frame = await grid(await open(file)); await unlock(frame);
      await runSql(frame, 'select * from "DatesTbl"'); await waitFor('rows', async () => (await row(frame, 1))[1] === 'beta');
      await edit(frame, 1, 1, 'BETA İ'); let status = await editStatus(frame); assert.equal(status, 'closed', status);
      await waitFor('grid shows the text', async () => (await row(frame, 1))[1] === 'BETA İ');
      await edit(frame, 1, 2, '2026-03-05'); status = await editStatus(frame); assert.equal(status, 'closed', status);
      const read = ref(`import openpyxl,zipfile
a,b=zipfile.ZipFile(sys.argv[1]),zipfile.ZipFile(sys.argv[2])
w=openpyxl.load_workbook(sys.argv[2]); s=w['Data']; h=w['Hidden']
print(json.dumps({'rows':[[s.cell(r,1).value,s.cell(r,2).value,s.cell(r,3).value.isoformat(),s.cell(r,3).number_format] for r in (2,3,4)],
'formula':s['E2'].value,'dv':[[str(v.sqref),v.formula1,v.formula2] for v in s.data_validations.dataValidation],
'hidden':[h.sheet_state,h['A1'].value,h['B1'].value],'changed':[n for n in a.namelist() if a.read(n)!=(b.read(n) if n in b.namelist() else None)],
'extra':[n for n in b.namelist() if n not in a.namelist()]}))`, path.join(fx, 'dated.xlsx'), file);
      const day = d => [`${d}T00:00:00`, 'yyyy-mm-dd'];
      assert.deepEqual(read.rows, [[1, 'alpha', ...day('2026-01-15')], [2, 'BETA İ', ...day('2026-03-05')], [3, 'gamma', ...day('2026-03-31')]]);
      assert.equal(read.formula, '=SUM(A2:A4)+Hidden!A1'); assert.deepEqual(read.dv, [['A2:A4', '0', '50']]);
      assert.deepEqual(read.hidden, ['hidden', 100, '=A1*2']);
      assert.deepEqual(read.changed.filter(n => !/sheet1\.xml$|workbook\.xml$|sharedStrings\.xml$/.test(n)), []); assert.deepEqual(read.extra, []);
      await closeAll(); const again = await grid(await open(file)); await runSql(again, 'select * from "DatesTbl"');
      await waitFor('reopened row', async () => { const x = await row(again, 1); return x[1] === 'BETA İ' && x[2].startsWith('2026-03-05'); });
    });

    await step('DR-16 R DuckDB reads the edited Parquet and DuckDB files', async () => {
      const files = [];
      for (const ext of ['parquet', 'duckdb']) {
        const file = await copy(`r.${ext}`, `dr16.${ext}`), frame = await grid(await open(file)); await unlock(frame);
        await runSql(frame, `select * from "${ext === 'parquet' ? 'dr16' : 'items'}"`);
        const hit = frame.locator('#results td[data-r]', { hasText: /^beta$/ }).first(); await hit.waitFor();
        await edit(frame, +(await hit.getAttribute('data-r')), +(await hit.getAttribute('data-c')), 'BETA İ');
        const status = await editStatus(frame); assert.equal(status, 'closed', status); files.push(file); await closeAll();
      }
      return execFileSync(process.env.DFV_RSCRIPT || 'Rscript', ['--vanilla', here('r_readback.R'), ...files],
        { env: { ...process.env, LANG: 'en_US.UTF-8', LC_ALL: 'en_US.UTF-8' }, stdio: 'pipe', timeout: 60000 }).toString().trim();
    });

    // ------------------------------------------------------------------ R-GATE
    await step('R-GATE formula tools absent with Formula Editing off', async () => {
      const file = path.join(ws, 'gate.pdf'); samplePdf(file); const before = await sha(file), known = new Set(frames()); launch(file);
      const frame = await waitFor('PDF UI', async () => { for (const f of frames()) if (!known.has(f) && await f.locator('#search, [id*=search]').count() && await activeFrame(f)) return f; });
      await sleep(3000);
      const seen = new Set();
      for (const tab of [null, ...await frame.locator('#workspace-tabs button, #workspace-tabs [role=tab], #workspace-tabs label').all(), frame.locator('#tools-more')]) {
        if (tab) await tab.click({ timeout: 1500 }).catch(() => {}); await sleep(500);
        for (const t of await frame.evaluate(() => [...document.querySelectorAll('button,[role=button],select option,a')].filter(e => e.checkVisibility?.()).map(e => `${e.id} ${e.textContent} ${e.title} ${e.getAttribute('aria-label') ?? ''}`.replace(/\s+/g, ' ').trim()))) seen.add(t);
      }
      const bad = [...seen].filter(t => /formula-(?:insert|edit|toggle)|\b(?:Insert|Edit) Formula\b/i.test(t));
      await unchanged(file, before); assert.deepEqual(bad, []); return `${seen.size} visible controls`;
    });

    const act = activationLog(user, extId); await step('extension activated without error', async () => assert.ok(act.activated && !act.error, act.error));
  } catch (e) { results.push('FAIL'); console.log(`FAIL smoke - ${e.message}`); } finally {
    stop(); await browser?.close().catch(() => {});
    if (clipboard) execFileSync('pbcopy', { input: clipboard });
    if (args.includes('--keep')) console.log(`kept ${root}`); else await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
    clearTimeout(deadline);
  }
  console.log(`${results.filter(r => r === 'PASS').length} pass, ${results.filter(r => r === 'FAIL').length} fail`);
  process.exit(results.includes('FAIL') || !results.length ? 1 : 0);
}
main();
