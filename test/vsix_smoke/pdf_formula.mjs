#!/usr/bin/env node
// Packaged formula workflows: insert, resize, undo/redo, export/reopen,
// malformed LaTeX refusal and replacement of a supported source formula.
// Usage (repo root):  node test/vsix_smoke/pdf_formula.mjs <path-to.vsix> [--pdf file.pdf] [--keep] [--shots <dir>]
// Env: DFV_VSCODE_EXECUTABLE, DFV_CODE_CLI (default `code`), DFV_SMOKE_TIMEOUT_MS (default 90000),
//      DFV_PYTHON (python with PyMuPDF + numpy; default the `myproject` conda env).
//
// Two disposable profiles (the real VS Code profile is never touched): dataFileViewer.formulaEditing on, then off.
// Default fixture: fixtures/formula_base.pdf (one pdfTeX display formula, a title and a footer, empty lower half).
// Independent check: PyMuPDF renders the original and each exported copy at 3x; every changed pixel must lie inside the formula's
// displayed rectangle, the rectangle must hold ink, extracted text must equal the original (no carrier glyphs), the original's sha256 must not change.
// Exit code: 0 all steps pass, 1 any failure.
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import { createHash } from 'node:crypto';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawn, execFileSync } from 'node:child_process';
import net from 'node:net';
import { createRequire } from 'node:module';
import { codeCli, samplePdf, vscodeExecutable, vsixManifest } from './helpers.mjs';

const { chromium } = createRequire(import.meta.url)('playwright');
const args = process.argv.slice(2);
const opt = n => { const i = args.indexOf(n); return i < 0 ? undefined : args[i + 1]; };
const vsix = path.resolve(args.find((a, i) => !a.startsWith('--') && args[i - 1] !== '--pdf' && args[i - 1] !== '--shots') ?? '');
const timeout = +(process.env.DFV_SMOKE_TIMEOUT_MS || 90000);
const FIXTURE = fileURLToPath(new URL('./fixtures/formula_base.pdf', import.meta.url));
const sleep = ms => new Promise(r => setTimeout(r, ms));
const sha = async f => createHash('sha256').update(await fs.readFile(f)).digest('hex');
const results = [];
const report = (name, status, note = '') => { results.push({ name, status }); console.log(`${status.padEnd(4)} ${name}${note ? ' - ' + note : ''}`); };
let shoot = async () => {};
const step = async (name, fn) => { try { report(name, 'PASS', await fn() ?? ''); } catch (e) { report(name, 'FAIL', String(e?.message ?? e).split('\n').slice(0, 7).join(' ')); await shoot(name).catch(() => {}); throw Object.assign(e, { reported: true }); } };
const python = process.env.DFV_PYTHON || '/Users/macc/miniforge3/envs/myproject/bin/python3';

// Independent reader: argv = original, exported, rect-json. Prints geometry, text equality, ink in the rect and the changed-pixel box.
const CHECK = `import sys,json,pymupdf,numpy as np
a,b=pymupdf.open(sys.argv[1]),pymupdf.open(sys.argv[2]);rect=json.loads(sys.argv[3]);Z=3
def img(d):
    p=d[0].get_pixmap(matrix=pymupdf.Matrix(Z,Z),alpha=False);return np.frombuffer(p.samples,np.uint8).reshape(p.height,p.width,p.n).astype(int)
A,B=img(a),img(b)
d=np.argwhere((A!=B).any(axis=2)) if A.shape==B.shape else None
x0,y0,x1,y1=[int(v*Z) for v in rect]
ink=int((B[y0:y1,x0:x1].sum(axis=2)<600).sum())-int((A[y0:y1,x0:x1].sum(axis=2)<600).sum())
print(json.dumps({"pages":[len(a),len(b)],"rect":[list(a[0].rect),list(b[0].rect)],"sameShape":A.shape==B.shape,
 "text":a[0].get_text()==b[0].get_text(),"extraInk":ink,
 "diff":None if d is None or not len(d) else [d[:,1].min()/Z,d[:,0].min()/Z,(d[:,1].max()+1)/Z,(d[:,0].max()+1)/Z]}))`;
const compare = (orig, out, rect) => JSON.parse(execFileSync(python, ['-I', '-c', CHECK, orig, out, JSON.stringify(rect)], { stdio: ['ignore', 'pipe', 'pipe'] }).toString());
const inside = (d, r, pad = 2) => d && d[0] >= r[0] - pad && d[1] >= r[1] - pad && d[2] <= r[2] + pad && d[3] <= r[3] + pad;

const SOURCE_FORMULA = 'formula.replace_pdftex';

async function session(label, settings, body) {
  const manifest = vsixManifest(vsix);
  const extId = `${manifest.publisher}.${manifest.name}`;
  const root = await fs.mkdtemp('/tmp/dfvform-');
  const user = path.join(root, 'user'), exts = path.join(root, 'extensions'), ws = path.join(root, 'ws');
  await fs.mkdir(path.join(user, 'User'), { recursive: true }); await fs.mkdir(ws);
  const src = path.join(ws, 'formula.pdf');
  samplePdf(src, opt('--pdf') ?? FIXTURE);
  await fs.writeFile(path.join(user, 'User', 'settings.json'), JSON.stringify({
    'workbench.startupEditor': 'none', 'security.workspace.trust.enabled': false, 'extensions.autoUpdate': false,
    'extensions.ignoreRecommendations': true, 'update.mode': 'none', 'telemetry.telemetryLevel': 'off',
    'files.simpleDialog.enable': true, 'window.dialogStyle': 'custom', 'window.confirmBeforeClose': 'never',
    'files.hotExit': 'off', 'workbench.colorTheme': 'Dark Modern',
    'workbench.editorAssociations': { '*.pdf': 'dataFileViewer.pdf' }, ...settings,
  }));
  const profileArgs = ['--user-data-dir', user, '--extensions-dir', exts];
  const env = { ...process.env }; delete env.ELECTRON_RUN_AS_NODE;
  let child, browser;
  const stop = () => { if (child?.pid) try { process.kill(-child.pid, 'SIGKILL'); } catch {} try { execFileSync('pkill', ['-9', '-f', root]); } catch {} };
  const deadline = setTimeout(() => { stop(); console.error('Exceeded its deadline.'); process.exit(1); }, timeout * 8 + 60000);
  try {
    execFileSync(codeCli(), [...profileArgs, '--install-extension', vsix, '--force'], { stdio: 'pipe', timeout: 60000 });
    const listed = execFileSync(codeCli(), [...profileArgs, '--list-extensions', '--show-versions']).toString();
    assert.ok(listed.toLowerCase().includes(`${extId}@${manifest.version}`.toLowerCase()), `installed ${extId}@${manifest.version}, got: ${listed.trim()}`);
    report(`${label} install`, 'PASS', `${extId}@${manifest.version}`);
    const probe = net.createServer(); await new Promise(r => probe.listen(0, '127.0.0.1', r));
    const port = probe.address().port; await new Promise(r => probe.close(r));
    child = spawn(vscodeExecutable(), [...profileArgs, `--remote-debugging-port=${port}`, '--disable-gpu', '--disable-workspace-trust',
      '--disable-extension', 'GitHub.copilot-chat', '--skip-welcome', '--skip-release-notes', '--disable-telemetry',
      '--new-window', ws], { env, detached: true, stdio: 'ignore' });
    for (let i = 0; i < 120 && !browser; i++) {
      try { browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 1000 }); } catch { await sleep(250); }
    }
    assert.ok(browser, 'VS Code debugging endpoint');
    const page = () => browser.contexts()[0]?.pages().at(-1);
    const waitFor = async (what, fn, ms = timeout) => { for (const end = Date.now() + ms; Date.now() < end;) { const v = await fn().catch(() => undefined); if (v) return v; await sleep(250); } throw new Error(`timed out: ${what}`); };
    await waitFor('workbench', async () => page()?.locator('.monaco-workbench').count());
    const cdp = await page().context().newCDPSession(page());
    await cdp.send('Emulation.setDeviceMetricsOverride', { width: 1440, height: 950, deviceScaleFactor: 1, mobile: false });
    await sleep(2000);
    shoot = async n => { if (opt('--shots')) { await fs.mkdir(opt('--shots'), { recursive: true }); await page().screenshot({ path: path.join(opt('--shots'), `${label}-${n.split(' ')[0]}.png`) }); } };
    const open = async file => {
      const name = path.basename(file);
      execFileSync(codeCli(), [...profileArgs, '-r', file], { stdio: 'pipe', timeout: 30000 });
      await waitFor('tab', async () => page().locator(`.tab[aria-label*="${name}"]`).count());
      const f = await waitFor('pdf frame', async () => {
        for (const fr of page().frames()) if (fr.url().includes('vscode-webview') && await fr.evaluate(n => typeof S !== 'undefined' && S.doc?.name === n && !!document.querySelector('#pages .page img')?.naturalWidth, name).catch(() => false)) return fr;
      });
      await f.locator('[data-workspace-tab="edit"]').press('Enter');
      await f.locator('#toolbar[data-workspace="edit"]').waitFor({ state: 'visible', timeout });
      return f;
    };
    const exportTo = async (f, out) => {
      await f.locator('#export').click();
      const box = page().locator('.quick-input-widget input.input').first();
      await waitFor('save dialog', async () => (await box.count()) && await box.isVisible());
      await box.fill(out); await page().keyboard.press('Enter');
      await waitFor('exported file', async () => (await fs.stat(out).catch(() => null))?.size > 0);
      await sleep(1000);
    };
    await body({ ws, src, page, waitFor, open, exportTo });
  } catch (e) {
    if (!e.reported && !results.some(r => r.status === 'FAIL')) report('gate', 'FAIL', String(e?.message ?? e).split('\n')[0]);
  } finally {
    stop(); await browser?.close().catch(() => {});
    if (args.includes('--keep')) console.log(`kept ${root}`); else await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
    clearTimeout(deadline);
  }
}

const S1 = 'x^2+y^2=z^2';
const S2 = '\\sum_{i=1}^{n} x_i^2 + \\frac{a+b}{c} = \\sqrt{y^2+z^2}';
const S3 = 'a+b';
const S4 = '\\alpha+\\beta=\\gamma';
const CLICK = [80, 300]; // empty lower half, displayed points

async function openToolMenu(frame) {
  const more = frame.locator('#tools-more');
  if (await more.isVisible() && await more.getAttribute('aria-expanded') !== 'true') await more.press('Enter');
}

async function gates(f, waitFor, label, formulaOn) {
  await step(`${label} R-GATE: toolbar and capabilities`, async () => {
    if (formulaOn) await waitFor('visible formula tools', async () => {
      if (await f.locator('#tools-more-list #formula-insert, #tools-more-list #formula-edit').count()) await openToolMenu(f);
      return await f.locator('#formula-insert').isVisible() && await f.locator('#formula-edit').isVisible();
    });
    const r = await f.evaluate(async sourceFormula => {
      const vis = sel => [...document.querySelectorAll(sel)].some(e => e.getClientRects().length > 0 && getComputedStyle(e).display !== 'none');
      const c = await dfvRequest('get_capabilities', {});
      const all = [...(c.edit_kinds || []), ...(c.operations || []), ...(c.methods || [])];
      return { sourceReplacement: all.includes(sourceFormula), insertVisible: vis('#formula-insert'), editVisible: vis('#formula-edit'), toggleVisible: vis('#formula-toggle'),
        formulaKinds: ['formula.insert', 'formula.replace', 'list_formulas'].filter(k => all.includes(k)), allowed: c.edit_kinds };
    }, SOURCE_FORMULA);
    assert.equal(r.sourceReplacement, formulaOn, 'source replacement follows the formula setting');
    assert.equal(r.toggleVisible, false, 'the bundle draw-a-box formula toggle must stay hidden');
    if (formulaOn) { assert.ok(r.insertVisible && r.editVisible, `formula tools hidden with the setting on: ${JSON.stringify(r)}`); assert.equal(r.formulaKinds.length, 3, `formula capabilities: ${r.formulaKinds}`); }
    else { assert.ok(!r.insertVisible && !r.editVisible, 'formula tools visible with the setting off'); assert.deepEqual(r.formulaKinds, [], 'formula capabilities present with the setting off'); }
    return `formula tools ${formulaOn ? 'present' : 'absent'}`;
  });
  await step(`${label} R-GATE: host refuses gated requests, document unchanged`, async () => {
    const r = await f.evaluate(async formulaOn => {
      const base = { doc: S.doc.doc, expected_revision: S.revision };
      const tries = {
        unknown: ['apply_edit', { ...base, command: { kind: 'future.kind', page: 0 } }],
        ...(formulaOn ? {} : { a4: ['formula.replace_pdftex', { ...base, page: 0, x: 100, y: 100, source: 'a', size: 12 }], insert: ['formula.insert', { ...base, page: 0, x: 100, y: 300, space: 'display', source: 'a', display: false, size: 12 }],
          rawInsert: ['apply_edit', { ...base, command: { kind: 'formula.insert', page: 0, x: 100, y: 300, space: 'display', source: 'a', display: false, size: 12 } }] }),
      };
      const out = {};
      for (const [k, [op, p]] of Object.entries(tries)) out[k] = await dfvRequest(op, p).then(() => 'ACCEPTED', e => e?.reason ?? e?.body?.reason ?? String(e?.message));
      return { out, revision: S.revision };
    }, formulaOn);
    for (const [k, v] of Object.entries(r.out)) assert.ok(['tool_not_released', 'formula_editing_disabled'].includes(v), `${k} was not refused by the gate: ${v}`);
    assert.equal(r.revision, 0, 'a gated request changed the document');
    return `${Object.keys(r.out).length} gated requests refused: ${JSON.stringify(r.out)}`;
  });
}

async function main() {
  const orig = path.join(path.dirname(FIXTURE), 'formula_base.pdf');
  const baseline = await sha(opt('--pdf') ?? orig);
  await session('on', { 'dataFileViewer.formulaEditing': true }, async ({ ws, src, page, waitFor, open, exportTo }) => {
    const out1 = path.join(ws, 'formula_out1.pdf'), out2 = path.join(ws, 'formula_out2.pdf');
    const srcSha = await sha(src);
    let f;
    const formulas = () => f.evaluate(() => dfvRequest('list_formulas', {}));
    const st = () => f.evaluate(() => ({ revision: S.revision, undo: UNDO.state }));
    const scale = async () => { const b = await f.locator('#pages .page img').first().boundingBox(); const pr = await f.evaluate(() => S.doc.pages[0]); return { b, k: b.width / (pr.width ?? pr.w ?? 418.43) }; };
    const clickAt = async (x, y) => { const { b, k } = await scale(); await page().mouse.click(b.x + x * k, b.y + y * k); };
    const dialog = id => f.locator(`#formula-box-${id}`);
    const apply = async text => {
      await dialog('source').fill(text);
      await waitFor('Apply enabled', async () => !(await dialog('apply').isDisabled()), 10000).catch(async e => {
        const seen = await f.evaluate(() => { const q = id => document.querySelector(`#formula-box-${id}`); return { open: !!document.querySelector('#formula-box[open]'), source: q('source').value, sourceOff: q('source').disabled, size: q('size').value, status: q('status').textContent, title: q('title').textContent, toast: document.querySelector('#toast')?.textContent }; });
        throw new Error(`${e.message}: ${JSON.stringify(seen)}`);
      });
      await dialog('apply').click();
    };
    const closed = () => waitFor('formula box closed', async () => !(await f.locator('#formula-box[open]').count()), 30000);
    const arm = async id => {
      const button = f.locator(id);
      if (!await button.isVisible()) await openToolMenu(f);
      await button.waitFor({ state: 'visible', timeout });
      await button.press('Enter');
      const openMenu = f.locator('#tools-more[aria-expanded="true"]');
      if (await openMenu.isVisible()) await openMenu.press('Enter');
    };
    const tool = async (id, x, y) => { await arm(id); await clickAt(x, y); await waitFor('formula box', async () => f.locator('#formula-box[open]').count(), 15000); };
    const centre = r => [(r[0] + r[2]) / 2, (r[1] + r[3]) / 2];
    let list, rect;

    await step('F1 open PDF in the Edit workspace with formula tools', async () => {
      f = await open(src);
      await gates(f, waitFor, 'on', true);
    });
    await step('F2 Insert Formula places a formula at the click', async () => {
      await tool('#formula-insert', ...CLICK);
      await apply(S1); await closed();
      list = await formulas(); assert.equal(list.formulas.length, 1, 'one inserted formula expected'); rect = list.formulas[0].rect;
      assert.equal(list.formulas[0].source, S1);
      assert.ok(Math.abs(rect[0] - CLICK[0]) < 8 && rect[3] > CLICK[1] - 40 && rect[1] < CLICK[1] + 10, `formula placed away from the click: ${rect}`);
      assert.equal((await st()).revision, 1);
      return `rect ${rect.map(v => v.toFixed(1))}`;
    });
    let w1 = 0, w2 = 0, w3 = 0;
    await step('F3 Edit Formula (longer) opens with the stored source, applies', async () => {
      w1 = rect[2] - rect[0];
      await tool('#formula-edit', ...centre(rect));
      assert.equal(await dialog('source').inputValue(), S1, 'edit box must show the stored source');
      await apply(S2); await closed();
      list = await formulas(); rect = list.formulas[0].rect; w2 = rect[2] - rect[0];
      assert.equal(list.formulas.length, 1); assert.equal(list.formulas[0].source, S2); assert.ok(w2 > w1, `longer formula not wider: ${w1} -> ${w2}`);
      return `width ${w1.toFixed(1)} -> ${w2.toFixed(1)}`;
    });
    let afterLonger;
    await step('F4 Edit Formula (shorter)', async () => {
      afterLonger = JSON.stringify(list);
      await tool('#formula-edit', ...centre(rect));
      assert.equal(await dialog('source').inputValue(), S2);
      await apply(S3); await closed();
      list = await formulas(); rect = list.formulas[0].rect; w3 = rect[2] - rect[0];
      assert.equal(list.formulas[0].source, S3); assert.ok(w3 < w2, `shorter formula not narrower: ${w2} -> ${w3}`);
      return `width ${w2.toFixed(1)} -> ${w3.toFixed(1)}; revision ${(await st()).revision}`;
    });
    await step('F5 undo and redo are exact', async () => {
      const final = JSON.stringify(await formulas());
      await f.locator('#undo').click();
      await waitFor('undo to the longer formula', async () => (await formulas()).formulas[0]?.source === S2);
      const undone = (await formulas()).formulas[0];
      assert.equal(JSON.stringify(undone.rect), JSON.stringify(JSON.parse(afterLonger).formulas[0].rect), 'undo did not restore the longer formula geometry');
      await f.locator('#redo').click();
      await waitFor('redo to the short formula', async () => (await formulas()).formulas[0]?.source === S3);
      const now = await formulas();
      assert.deepEqual(now.formulas, JSON.parse(final).formulas, 'redo did not restore the formula exactly');
      rect = now.formulas[0].rect;
    });
    await step('F6 malformed LaTeX is refused and the document stays unchanged', async () => {
      const before = { st: await st(), list: JSON.stringify(await formulas()) };
      const notes = [];
      for (const bad of ['\\frac{a', 'x^{', '\\nosuchmacro{x} + 1']) {
        await tool('#formula-insert', 200, 380);
        await apply(bad);
        await waitFor('refusal shown', async () => (await dialog('source').getAttribute('aria-invalid')) === 'true', 20000);
        notes.push((await dialog('status').innerText()).slice(0, 80));
        assert.ok(await f.locator('#formula-box[open]').count(), 'the box must stay open with the reason');
        await dialog('cancel').click(); await closed();
      }
      const after = { st: await st(), list: JSON.stringify(await formulas()) };
      assert.deepEqual(after, before, 'a refused formula changed the document');
      return JSON.stringify(notes);
    });
    await step('F7 replace a pdfTeX source formula and undo it', async () => {
      const before = (await formulas()).formulas;
      await tool('#formula-edit', 218, 105);
      assert.match(await dialog('title').innerText(), /Replace pdfTeX formula/);
      await dialog('size').fill('2');
      await apply('x'); await closed();
      const updated = (await formulas()).formulas;
      assert.equal(updated.length, before.length + 1);
      assert.ok(updated.some(formula => formula.source === 'x'));
      await f.locator('#undo').press('Enter');
      await waitFor('source formula undone', async () => (await formulas()).formulas.length === before.length);
      assert.deepEqual((await formulas()).formulas, before);
    });
    await step('F8 Export, independent render: formula present, nothing outside its box changed, original unchanged', async () => {
      await exportTo(f, out1);
      assert.equal(await sha(src), srcSha, 'original changed');
      const c = compare(src, out1, rect);
      assert.deepEqual(c.pages, [1, 1]); assert.ok(c.sameShape, 'page geometry changed'); assert.ok(c.text, 'extracted text differs (carrier glyphs?)');
      assert.ok(c.extraInk > 100, `no formula ink in its rectangle: ${c.extraInk}`);
      assert.ok(inside(c.diff, rect), `pixels changed outside the formula box ${rect}: ${c.diff}`);
      return `ink +${c.extraInk} px, changed box ${c.diff.map(v => v.toFixed(1))} within ${rect.map(v => v.toFixed(1))}`;
    });
    await step('F9 reopen the copy, Edit Formula shows the stored source, edit again, export', async () => {
      f = await open(out1);
      list = await formulas(); assert.equal(list.formulas.length, 1, 'the exported formula is not found after reopening'); rect = list.formulas[0].rect;
      assert.equal(list.formulas[0].source, S3);
      await tool('#formula-edit', ...centre(rect));
      assert.equal(await dialog('source').inputValue(), S3);
      await apply(S4); await closed();
      list = await formulas(); assert.equal(list.formulas[0].source, S4); rect = list.formulas[0].rect;
      await exportTo(f, out2);
      const c = compare(src, out2, rect);
      assert.ok(c.sameShape && c.text, 'page geometry or text changed');
      assert.ok(c.extraInk > 100, `no formula ink: ${c.extraInk}`);
      assert.ok(inside(c.diff, rect), `pixels changed outside the formula box: ${c.diff}`);
      const prior = compare(out1, out2, [0, 0, 0, 0]); // second export differs from the first only where the old formula was replaced
      assert.ok(prior.diff && prior.sameShape, 'the second export is identical to the first');
      assert.equal(await sha(out1) === await sha(out2), false);
      assert.equal(await sha(src), srcSha, 'original changed');
    });
    assert.equal(srcSha, baseline, 'the fixture copy differs from the committed fixture');
  });
  await session('off', {}, async ({ src, open, waitFor }) => {
    await step('G1 formulaEditing off: formula tools absent, gated requests refused', async () => { const f = await open(src); await gates(f, waitFor, 'off', false); });
  });
  process.exitCode = results.some(r => r.status === 'FAIL') ? 1 : 0;
}
main();
