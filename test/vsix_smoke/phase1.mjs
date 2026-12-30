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
        await page().locator('.tabs-container .tab').first().click({ timeout: 2000 }).catch(() => {}); await page().keyboard.press('Meta+W'); await sleep(300);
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
        console.log(`FAIL ${name} - ${String(e.message).split('\n').slice(0, 6).join(' / ').slice(0, 600)}\n     toasts ${JSON.stringify((await toasts().catch(() => [])).map(x => x.slice(0, 300)))}\n     webviews ${JSON.stringify(texts.filter(Boolean))}`);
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
      await page().mouse.move(box.x + box.width * 0.5, y); await page().mouse.down(); await page().mouse.move(box.x + box.width * 0.52, y, { steps: 8 }); await page().mouse.up();
      const zoomed = await waitFor('exact points after zoom', async () => { const t = await chart.locator('.chart-title').innerText(); return !t.includes('reduced') && t; });
      await chart.locator('.chart-reset').click(); await waitFor('reduced again', async () => (await chart.locator('.chart-title').innerText()).includes('1,000,000'));
      await unchanged(file, before); return `${title} -> ${zoomed}`;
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
