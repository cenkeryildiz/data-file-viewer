#!/usr/bin/env node
// P7-P10 packaged-VSIX smoke: drives the PDF editor's DOM in a disposable VS Code profile, exports a copy, reads it back with PyMuPDF.
//
// Usage (repo root):  node test/vsix_smoke/pdf_advanced.mjs [path-to.vsix] [--only P7,P9] [--keep] [--shots <dir>]
// Env: DFV_VSCODE_EXECUTABLE, DFV_CODE_CLI, DFV_SMOKE_TIMEOUT_MS (per wait, default 60000), DFV_PYTHON (python with PyMuPDF).
// Fixtures are generated into the profile by fixtures/make_advanced_fixtures.py; the files the viewer opens are copies, and every
// export-to-new-file flow checks that the copy's SHA-256 is unchanged. PyMuPDF reads through pdf_advanced_read.py.
//
//   P7  style one word (bold), centre a paragraph, bullet list, Add text
//   P8  move and resize a picture, nudge a rectangle, add p8_add.png (the file dialog is answered by the harness), recolour (N/A: no control)
//   P9  fill text/checkbox/radio/dropdown, Add field, Field settings (new and existing field), Make a completed copy (flatten)
//   P10 hide a layer, change a tag and the reading order, grow a table cell with "Make room below", refuse a merged cell
// Prints PASS/FAIL/N/A per check; exit 1 if any FAIL.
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
const repo = path.resolve(here('../..'));
const version = JSON.parse(await fs.readFile(path.join(repo, 'package.json'), 'utf8')).version;
const vsix = path.resolve(args.find((a, i) => !a.startsWith('--') && !['--shots', '--only'].includes(args[i - 1])) ?? path.join(repo, `data-file-viewer-${version}.vsix`));
const only = (opt('--only') ?? 'P7,P8,P9,P10').toUpperCase().split(',').map(s => s.trim());
const timeout = +(process.env.DFV_SMOKE_TIMEOUT_MS || 60000);
const python = process.env.DFV_PYTHON || '/Users/macc/miniforge3/envs/myproject/bin/python3';
const sleep = ms => new Promise(r => setTimeout(r, ms));
const sha = async f => createHash('sha256').update(await fs.readFile(f)).digest('hex');
const read = f => JSON.parse(execFileSync(python, ['-I', here('pdf_advanced_read.py'), f], { stdio: ['ignore', 'pipe', 'pipe'], maxBuffer: 1 << 26 }).toString());
const near = (a, b, tol, what) => assert.ok(Math.abs(a - b) <= tol, `${what}: ${a} is not within ${tol} of ${b}`);
const results = [];
const PW = 400, PH = 300; // every fixture page, in points

async function main() {
  const manifest = vsixManifest(vsix);
  const extId = `${manifest.publisher}.${manifest.name}`;
  const root = await fs.mkdtemp('/tmp/dfva-');
  const shots = opt('--shots') ? path.resolve(opt('--shots')) : '/tmp/dfva-shots';
  await fs.mkdir(shots, { recursive: true });
  const user = path.join(root, 'user'), exts = path.join(root, 'extensions'), ws = path.join(root, 'ws'), fx = path.join(root, 'fixtures');
  await fs.mkdir(path.join(user, 'User'), { recursive: true }); await fs.mkdir(ws); await fs.mkdir(fx);
  execFileSync(python, ['-I', here('fixtures/make_advanced_fixtures.py'), fx], { stdio: 'pipe' });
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
  const deadline = setTimeout(() => { stop(); console.error('pdf_advanced exceeded its deadline.'); process.exit(1); }, 25 * 60000);
  try {
    execFileSync(codeCli(), [...profileArgs, '--install-extension', vsix, '--force'], { stdio: 'pipe', timeout: 90000 });
    console.log(`profile ${root}\nvsix ${path.basename(vsix)} (${extId}@${manifest.version}); groups ${only.join(',')}`);
    const probe = net.createServer(); await new Promise(r => probe.listen(0, '127.0.0.1', r));
    const port = probe.address().port; await new Promise(r => probe.close(r));
    child = spawn(vscodeExecutable(), [...profileArgs, `--remote-debugging-port=${port}`, '--disable-gpu', '--disable-workspace-trust',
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
    let F, current;
    const $ = s => F.locator(s);
    const rev = () => F.evaluate(() => S.revision);
    const snap = () => F.evaluate(() => ({ revision: S.revision, edits: document.getElementById('editinfo').textContent, toast: document.getElementById('toast').textContent.trim(), draft: S.draft && { refusal: S.draft.refusal?.code }, more: { open: document.getElementById('tools-more')?.getAttribute('aria-expanded'), kids: [...document.querySelectorAll('#tools-more-list > *')].map(e => e.id || e.className) }, errs: window.__errs?.slice(-3), armed: document.querySelector('#native-text-tools > button')?.getAttribute('aria-pressed'), fieldsHidden: document.querySelector('#native-text-tools span')?.hidden })).catch(() => ({}));
    const shot = async name => { const p = path.join(shots, `${name}.png`); await page().screenshot({ path: p }).catch(() => {}); return p; };
    const na = reason => { throw Object.assign(new Error(reason), { notAutomatable: true }); };
    const record = (name, status, note = '') => { results.push({ name, status }); console.log(`${status.padEnd(4)} ${name}${note ? ' - ' + note : ''}`); };
    const run = async (name, fn) => {
      try { record(name, 'PASS', (await fn()) ?? ''); }
      catch (e) {
        const status = e.notAutomatable ? 'N/A' : 'FAIL';
        results.push({ name, status });
        console.log(`${status.padEnd(4)} ${name} - ${String(e.message).split('\n').slice(0, 6).join(' | ')}${e.notAutomatable ? '' : `\n     state ${JSON.stringify(await snap())}\n     screenshot ${await shot(name.replace(/\W+/g, '_'))}`}`);
      }
    };
    const toast = () => $('#toast').innerText().catch(() => '').then(t => t.trim());
    const answerModal = async button => {
      const dialog = page().locator('.monaco-dialog-box');
      await until('host modal dialog', async () => (await dialog.count()) > 0, 10000);
      const msg = (await dialog.innerText()).replace(/\s+/g, ' ');
      await dialog.getByRole('button', { name: button }).click();
      return msg;
    };
    /** Open fixture `file` as ws/<name>; the copy's SHA-256 is kept for the "original unchanged" checks. */
    const openDoc = async (file, name = file) => {
      const dst = path.join(ws, name); await fs.copyFile(path.join(fx, file), dst);
      const hash = await sha(dst);
      execFileSync(codeCli(), [...profileArgs, '-r', dst], { stdio: 'pipe', timeout: 30000 });
      F = await waitFor(`webview of ${name}`, async () => {
        for (const f of page().frames().filter(f => f.url().includes('vscode-webview')))
          if (await f.evaluate(n => typeof S !== 'undefined' && S.doc?.name === n && !!document.querySelector('#page-0 img, #page-0 canvas'), name)) return f;
      });
      await F.evaluate(() => { window.__errs = []; window.addEventListener('message', ({ data }) => { if (data?.type === 'res' && data.error) window.__errs.push(String(data.error?.message ?? JSON.stringify(data.error)).slice(0, 160)); }); });
      current = { name, dst, hash };
      return current;
    };
    const closeDoc = async () => { // each document is closed unsaved; its worker goes with it
      const name = current?.name; if (!name) return;
      try {
        await page().locator('.tab').filter({ hasText: name }).first().click();
        await page().keyboard.press('Meta+w');
        const dialog = page().locator('.monaco-dialog-box');
        await sleep(800);
        if (await dialog.count()) await dialog.getByRole('button', { name: "Don't Save" }).click();
        await until(`${name} closed`, async () => !(await page().locator('.tab').filter({ hasText: name }).count()), 8000);
      } catch (e) { console.log(`note: could not close ${name}: ${String(e.message).split('\n')[0]}`); }
    };
    const tab = n => $(`[data-workspace-tab="${n}"]`).click();
    const edited = async fn => { const before = await rev(); await fn(); await until('document revision grows', async () => (await rev()) > before, 30000); await sleep(500); };
    const clickTool = async sel => { if (!(await $(sel).first().isVisible())) await $('#tools-more').click(); await $(sel).first().click(); };
    const pageReady = async () => { await $('#page-0').scrollIntoViewIfNeeded(); await until('page image', () => F.evaluate(() => { const i = document.querySelector('#page-0 img'); return !i || (i.complete && i.naturalWidth); })); };
    /** Absolute screen point of (x, y) points from the page's top-left corner. */
    const at = async (x, y, i = 0) => { const b = await $(`#page-${i}`).boundingBox(); return [b.x + x * b.width / PW, b.y + y * b.height / PH, b.width / PW]; };
    const click = async (x, y) => { const [a, b] = await at(x, y); await page().mouse.click(a, b); };
    const dbl = async (x, y) => { await pageReady(); const [a, b] = await at(x, y); await page().mouse.dblclick(a, b); };
    const drag = async (from, to, steps = 6) => { const m = page().mouse; await m.move(...from); await m.down(); await m.move(...to, { steps }); await m.up(); };
    const center = async sel => { const b = await $(sel).first().boundingBox(); return [b.x + b.width / 2, b.y + b.height / 2]; };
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
    const selectWord = async (x, y) => {
      await dbl(x, y);
      await until('word selected', () => F.evaluate(() => !!SEL.range));
    };
    const line = (d, text) => d.lines.find(l => l[1] === text);
    const group = name => only.includes(name);

    // ================================ P7: typography ================================
    if (group('P7')) {
      const fixture = await openDoc('p7.pdf'), before = read(fixture.dst);
      await tab('edit'); await pageReady();
      await run('P7 style one word: bold "beta"', async () => {
        await selectWord(68, 35);
        await until('Bold enabled', async () => !(await $('#stylegroup [data-style="bold"]').first().isDisabled()), 15000);
        await edited(() => clickTool('#stylegroup [data-style="bold"]'));
      });
      await run('P7 centre a paragraph', async () => {
        await selectWord(38, 105);
        await edited(() => clickTool('button[aria-label="Align centre"]'));
      });
      await run('P7 make a bullet list', async () => {
        await selectWord(38, 175);
        await edited(() => clickTool('button[aria-label="Bulleted list"]'));
      });
      await run('P7 add a text box', async () => {
        await clickTool('#native-text-tools > button');
        await until('armed', async () => (await $('#native-text-tools > button').getAttribute('aria-pressed')) === 'true');
        await edited(async () => {
          await click(240, 150);
          await until('insert form built', () => F.evaluate(() => !document.querySelector('#native-text-tools span').hidden));
          const apply = $('#native-text-tools').getByRole('button', { name: 'Apply', exact: true });
          // the group sits in More when the toolbar is narrow, and More closes on focus changes: open it again whenever the control is not shown
          const shown = async loc => { for (let i = 0; i < 4 && !(await loc.isVisible()); i++) { await $('#tools-more').click(); await sleep(300); } };
          await shown($('#native-text-tools textarea')); await $('#native-text-tools textarea').fill('Inserted note');
          await sleep(500); await shown(apply); await apply.click();
        });
      });
      let out, after;
      await run('P7 export a copy', async () => { out = await exportTo('p7_out.pdf'); after = read(out); assert.equal(after.pages, 1); return `${(await fs.stat(out)).size} bytes; original sha unchanged`; });
      if (after) {
        await run('P7 read back: only "beta" is bold, the paragraph keeps its words', async () => {
          // a real bold face, or faux bold (the glyphs stroked as well as filled): the word is, nothing else is
          const bold = s => /bold/i.test(s[2]) || (s[3] & 16);
          assert.ok(!after.spans.some(bold), `a whole span turned bold: ${JSON.stringify(after.spans.filter(bold))}`);
          assert.deepEqual(after.stroked.map(s => s[0]), ['beta'], `stroked text: ${JSON.stringify(after.stroked)}`);
          const para = after.lines.filter(l => l[0][1] < 80).map(l => l[1]).join(' ');
          assert.equal(para.replace(/\s+/g, ' ').trim(), 'Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu', para);
          return `stroked ${JSON.stringify(after.stroked)}`;
        });
        await run('P7 read back: second paragraph is centred', async () => {
          const [a, b] = ['Centre this paragraph now', 'second line is short'].map(t => line(after, t));
          assert.ok(a && b, `lines: ${JSON.stringify(after.lines)}`);
          near((a[0][0] + a[0][2]) / 2, (b[0][0] + b[0][2]) / 2, 2, 'line centres');
          assert.ok(b[0][0] > a[0][0] + 5, 'the short line is indented');
          return `line 2 starts at ${b[0][0]}, line 1 at ${a[0][0]}`;
        });
        await run('P7 read back: third paragraph is a bullet list', async () => {
          const rows = after.lines.filter(l => l[0][1] > 150 && l[0][1] < 215).map(l => l[1]);
          // the marker's indent narrows the rows, so the words may re-wrap; the marker leads and every word stays in order
          assert.ok(/^[•▪●·‣◦-]\s*Bullet item first line/.test(rows[0]), `rows: ${JSON.stringify(rows)}`);
          assert.equal(rows.join(' ').replace(/^[•▪●·‣◦-]\s*/, '').replace(/\s+/g, ' '), 'Bullet item first line here and its second line', `rows: ${JSON.stringify(rows)}`);
          return JSON.stringify(rows);
        });
        await run('P7 read back: inserted text sits where it was clicked', async () => {
          const t = line(after, 'Inserted note');
          assert.ok(t, `lines: ${JSON.stringify(after.lines.map(l => l[1]))}`);
          near(t[0][0], 240, 4, 'x'); assert.ok(t[0][1] > 135 && t[0][3] < 175, `y ${t[0][1]}..${t[0][3]}`);
          assert.deepEqual(line(after, 'page 1'), line(before, 'page 1'), 'footer moved');
          return JSON.stringify(t[0]);
        });
      }
      await closeDoc();
    }

    // ================================ P8: pictures and shapes ================================
    if (group('P8')) {
      const fixture = await openDoc('p8.pdf'), before = read(fixture.dst);
      await tab('edit'); await pageReady();
      const target = (cx, cy, dx, dy) => at(cx + dx, cy + dy).then(p => p.slice(0, 2));
      await run('P8 move the picture', async () => {
        await click(80, 80);
        await until('picture selected', () => $('.obj-sel').count());
        const from = await center('.obj-sel'), to = await target(80, 80, 60, 40), start = await at(80, 80);
        await drag([from[0], from[1]], to);
        await until('preview offered', () => $('.obj-preview').count());
        await $('.obj-bar button[aria-label^="Apply this change"]').click();
        await until('picture moved', async () => (await rev()) === 1); await sleep(800);
        return `dragged by (60, 40) pt (start px ${start.slice(0, 2).map(Math.round)})`;
      });
      await run('P8 resize the picture from its corner', async () => {
        await until('picture selected again', () => $('.obj-sel .shape-h[data-h="se"]').count());
        const h = await center('.obj-sel .shape-h[data-h="se"]'), to = await target(180, 140, 40, 20);
        await drag(h, to);
        await until('preview offered', () => $('.obj-preview').count());
        await $('.obj-bar button[aria-label^="Apply this change"]').click();
        await until('picture resized', async () => (await rev()) === 2); await sleep(800);
      });
      await run('P8 move the rectangle with the arrow keys', async () => {
        await click(280, 150);
        await until('shape selected', () => $('.obj-sel').count());
        await $('.obj-sel').first().focus();
        await $('.obj-sel').first().press('Shift+ArrowRight');
        await until('preview offered', () => $('.obj-preview').count());
        await edited(() => $('.obj-sel').first().press('Enter'));
      });
      await run('P8 add the picture p8_add.png', async () => {
        const [chooser] = await Promise.all([
          page().waitForEvent('filechooser', { timeout: 10000 }).catch(() => null),
          clickTool('#object-tools > button'),
        ]);
        if (!chooser) na('the file dialog is native and was not intercepted by the harness');
        await chooser.setFiles(path.join(fx, 'p8_add.png'));
        await until('armed', async () => (await $('#object-tools > button').getAttribute('aria-pressed')) === 'true', 10000);
        await edited(() => click(200, 215));
      });
      await run('P8 recolour the rectangle', async () => na('the Edit object bar has Rotate, Flip, Front, Back and Delete only (objects.js buttons()); no colour control exists for page shapes'));
      let out, after;
      await run('P8 export a copy', async () => { out = await exportTo('p8_out.pdf'); after = read(out); return `${(await fs.stat(out)).size} bytes; original sha unchanged`; });
      if (after) {
        await run('P8 read back: picture moved and resized', async () => {
          const im = after.images.find(r => r[2] - r[0] > 90 && r[3] - r[1] < 100 && r[0] < 150);
          assert.ok(im, `images: ${JSON.stringify(after.images)}`);
          near(im[0], 100, 2.5, 'left'); near(im[1], 100, 2.5, 'top'); near(im[2] - im[0], 120, 3, 'width'); near(im[3] - im[1], 60, 3, 'height');
          return `${JSON.stringify(before.images[0])} -> ${JSON.stringify(im)}`;
        });
        await run('P8 read back: rectangle moved 10 pt right, colour kept', async () => {
          const r = after.paths.find(p => p.fill && Math.abs(p.fill[2] - 0.8) < 0.01);
          assert.ok(r, `paths: ${JSON.stringify(after.paths)}`);
          near(r.rect[0], 230, 1, 'left'); near(r.rect[2], 330, 1, 'right'); near(r.rect[1], 120, 1, 'top');
          return JSON.stringify(r.rect);
        });
        await run('P8 read back: the added picture sits at the click', async () => {
          assert.equal(after.images.length, 2, `images: ${JSON.stringify(after.images)}`);
          const added = after.images.find(r => r[0] > 150);
          near(added[0], 200, 3, 'left'); near(added[1], 215, 3, 'top'); near(added[2] - added[0], 72, 2, 'width'); near(added[3] - added[1], 36, 2, 'height');
          return JSON.stringify(added);
        });
      }
      await closeDoc();
    }

    // ================================ P9: forms ================================
    if (group('P9')) {
      const fixture = await openDoc('p9.pdf'), before = read(fixture.dst);
      await tab('edit'); await pageReady();
      await until('form fields loaded', () => F.evaluate(() => !!document.querySelector('#field-tools')));
      const pop = '.form-pop';
      const field = async (x, y) => { await click(x, y); await until('field popover', () => $(pop).count()); };
      const apply = () => edited(() => $(`${pop} button[aria-label="Apply this value to the field"]`).click());
      await run('P9 fill a text field', async () => { await field(200, 49); await $(`${pop} input[type=text]`).first().fill('Cenker Yildiz'); await apply(); });
      await run('P9 fill the second text field', async () => { await field(200, 79); await $(`${pop} input[type=text]`).first().fill('Barcelona'); await apply(); });
      await run('P9 tick the checkbox', async () => { await field(127, 107); await $(`${pop} > label.form-check input`).check(); await apply(); });
      await run('P9 choose a radio button', async () => { await field(187, 137); await $(`${pop} > fieldset.form-radios input[type=radio]`).last().check(); await apply(); });
      await run('P9 pick a dropdown value', async () => {
        await field(200, 189);
        if (await $(`${pop} > select`).count()) await $(`${pop} > select`).selectOption('Spain'); else await $(`${pop} > input[type=text]`).fill('Spain');
        await apply();
      });
      await run('P9 Add field: a new text field and its settings', async () => {
        await $('#field-tools button').click();
        await $('.field-menu').getByRole('menuitem', { name: 'Text', exact: true }).click();
        const a = await at(120, 225), b = await at(300, 245);
        await edited(() => drag(a.slice(0, 2), b.slice(0, 2)));
        await until('popover of the new field', () => $(pop).count());
        await $(`${pop} summary`).click();
        await $(`${pop} input[aria-label="Field name"]`).fill('email');
        await $(`${pop} input[placeholder^="Shown when"]`).fill('Your e-mail');
        await $(`${pop} .form-check`).filter({ hasText: 'Required' }).locator('input').check();
        await edited(() => $(`${pop} button[aria-label="Apply the changed settings to this field"]`).click());
        await until('popover reopened under the new name', () => F.evaluate(() => /email/.test(document.querySelector('.form-pop .form-title')?.textContent ?? '')));
        await $(`${pop} input[type=text]`).first().fill('me@example.org'); await apply();
      });
      await run('P9 Field settings on an existing dropdown: add a choice', async () => {
        await field(200, 189);
        await $(`${pop} summary`).click();
        await $(`${pop} button[aria-label="Add a choice"]`).click();
        await $(`${pop} .form-choice input`).last().fill('Italy');
        await edited(() => $(`${pop} button[aria-label="Apply the changed settings to this field"]`).click());
      });
      await run('P9 Field settings on "city": tooltip', async () => {
        await field(200, 79);
        await $(`${pop} summary`).click();
        await $(`${pop} input[placeholder^="Shown when"]`).fill('Town or city');
        await edited(() => $(`${pop} button[aria-label="Apply the changed settings to this field"]`).click());
      });
      let out, after;
      await run('P9 export a copy', async () => { out = await exportTo('p9_out.pdf'); after = read(out); return `${(await fs.stat(out)).size} bytes; original sha unchanged`; });
      if (after) {
        const w = n => after.widgets.find(x => x.name === n);
        await run('P9 read back: values of the text, checkbox, radio and dropdown', async () => {
          assert.equal(w('name')?.value, 'Cenker Yildiz'); assert.equal(w('city')?.value, 'Barcelona');
          assert.ok(!['Off', 'False', ''].includes(w('agree')?.value), `checkbox ${w('agree')?.value}`);
          // PyMuPDF reports each radio widget's own state: the chosen one reads 'Large', the other 'Off'
          assert.deepEqual(after.widgets.filter(x => x.name === 'size').map(x => x.value), ['Off', 'Large'], JSON.stringify(after.widgets.filter(x => x.name === 'size')));
          assert.equal(w('country')?.value, 'Spain');
          assert.equal(before.widgets.find(x => x.name === 'name').value, '', 'the fixture starts empty');
          return `checkbox ${w('agree').value}`;
        });
        await run('P9 read back: the new field and its settings', async () => {
          const e = w('email');
          assert.ok(e, `widgets: ${JSON.stringify(after.widgets.map(x => x.name))}`);
          assert.equal(e.value, 'me@example.org'); assert.equal(e.tip, 'Your e-mail'); assert.ok(e.flags & 2, `required bit in ${e.flags}`);
          near(e.rect[0], 120, 2, 'left'); near(e.rect[1], 225, 2, 'top'); near(e.rect[2], 300, 2, 'right'); near(e.rect[3], 245, 2, 'bottom');
          return JSON.stringify(e.rect);
        });
        await run('P9 read back: dropdown choices and tooltip changed', async () => {
          assert.ok(w('country').choices.map(String).some(c => c.includes('Italy')), JSON.stringify(w('country').choices));
          assert.equal(w('city').tip, 'Town or city');
          return JSON.stringify(w('country').choices);
        });
      }
      await run('P9 Make a completed copy (flatten), export, no fields left', async () => {
        await field(200, 49);
        await $(`${pop} button[aria-label^="Turn every field in the document into fixed page content"]`).click();
        await edited(() => answerModal('Make copy'));
        const flat = read(await exportTo('p9_flat.pdf'));
        assert.equal(flat.widgets.length, 0, `fields left: ${JSON.stringify(flat.widgets.map(x => x.name))}`);
        for (const s of ['Cenker Yildiz', 'Barcelona', 'me@example.org']) assert.ok(flat.text.includes(s), `"${s}" is not page text any more: ${JSON.stringify(flat.text)}`);
      });
      await closeDoc();
    }

    // ================================ P10: layers, tags, tables ================================
    if (group('P10')) {
      const fixture = await openDoc('p10_layers.pdf'), before = read(fixture.dst);
      const sidebar = async id => {
        await until(`${id} tab offered`, () => F.evaluate(i => !document.getElementById(`sidebar-tab-${i}`)?.hidden && !!document.getElementById(`sidebar-tab-${i}`), id), 20000);
        if (!(await $(`#sidebar-tab-${id}`).isVisible())) await $('#rail-toggle').click();
        await $(`#sidebar-tab-${id}`).click();
        await until(`${id} panel shown`, () => $(`#${id}-panel`).isVisible());
      };
      await run('P10 hide the layer "Notes"', async () => {
        await sidebar('layers');
        await edited(() => $('#layers-panel input[aria-label^="Shown when the file opens: Notes"]').uncheck());
      });
      await run('P10 change a tag: heading H1 to H2', async () => {
        await sidebar('reading');
        await $('#reading-panel .st-item').filter({ hasText: 'Heading' }).first().click();
        await $('#reading-panel [data-key="f-role"]').selectOption('H2');
        await edited(() => $('#reading-panel [data-key="apply"]').click());
      });
      await run('P10 move the reading order: "Para two" before "Para one"', async () => {
        await sidebar('reading');
        await $('#reading-panel .st-item').filter({ hasText: 'Para two' }).first().click();
        await edited(() => $('#reading-panel [data-key="up"]').click());
      });
      let after;
      await run('P10 export a copy', async () => { const out = await exportTo('p10_layers_out.pdf'); after = read(out); return `${(await fs.stat(out)).size} bytes; original sha unchanged`; });
      if (after) {
        await run('P10 read back: layer states', async () => {
          assert.deepEqual(before.layers, { Notes: true, Background: true });
          assert.deepEqual(after.layers, { Notes: false, Background: true });
          assert.ok(after.raw.includes('(Notes layer text)'), 'the layer content itself is kept'); // extracted text skips hidden layers
        });
        await run('P10 read back: heading tag and reading order', async () => {
          const tag = t => after.tags.find(x => x.T === t);
          assert.equal(tag('Heading')?.S, '/H2', JSON.stringify(after.tags));
          assert.deepEqual(after.tags.find(x => x.S === '/Document').kids, ['Heading', 'Para two', 'Para one'], JSON.stringify(after.tags));
          assert.deepEqual(before.tags.find(x => x.S === '/Document').kids, ['Heading', 'Para one', 'Para two']);
        });
      }
      await closeDoc();

      // ---- tables: a cell paragraph grows with consent; a cell that spans a grid line is refused ----
      const openCell = async () => {
        await tab('edit'); await pageReady();
        await until('run boxes', () => $('.tspan').count());
        await $('.tspan').first().click();
        await until('paragraph editor', () => $('#editor .iptext').count(), 20000);
        await until('first preview', () => F.evaluate(() => S.draft?.token && S.draft.readyGen === S.draft.gen || S.draft?.refusal), 20000);
      };
      const LONG = 'Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega alpha beta gamma delta';
      const typeLong = async () => {
        await $('#editor .iptext').fill(LONG);
        await until('typed text reaches the draft', () => F.evaluate(t => S.draft?.gen > 0 && S.draft.text() === t, LONG), 15000);
        await until('answer for the new text', () => F.evaluate(() => S.draft?.refusal || (S.draft?.token && S.draft.readyGen === S.draft.gen)), 20000);
      };
      const tbl = await openDoc('p10_table.pdf'), t0 = read(tbl.dst);
      let grown;
      await run('P10 table cell grows: growth consent, then Make room below', async () => {
        await openCell(); await typeLong();
        // the typed source is checkpointed for recovery (0.3.2-0.3.3 refused every paragraph checkpoint)
        await until('draft checkpoint confirmed', () => F.evaluate(() => document.getElementById('draft-recovery-status')?.textContent === 'Draft recovery updated'), 20000);
        assert.ok(await $('#ipgrowbox').isVisible(), `growth consent offered for ${await F.evaluate(() => S.draft.refusal?.code)}`);
        await $('#ipgrowbox').check();
        await until('Make room below offered', () => $('#ipmovebelow').isVisible(), 20000);
        assert.ok(await $('#ipsave').isDisabled(), 'Apply stays disabled until the move is previewed');
        assert.equal(await rev(), 0);
        await $('#ipmovebelow').click();
        await until('move preview', () => F.evaluate(() => S.draft?.result?.moved_below?.height > 0 && S.draft.readyGen === S.draft.gen), 20000);
        await until('Apply enabled', async () => !(await $('#ipsave').isDisabled()), 20000);
        await edited(() => $('#ipsave').click());
        await until('editor closed', async () => !(await $('#editor').count()), 20000);
        grown = await exportTo('p10_table_out.pdf');
      });
      if (grown) await run('P10 read back: cell wraps, rows below move together, neighbour stays', async () => {
        const d = read(grown), dy = line(d, 'Second row A')[0][1] - line(t0, 'Second row A')[0][1];
        assert.ok(dy > 5, `row moved ${dy}`);
        near(line(d, 'Caption below table')[0][1] - line(t0, 'Caption below table')[0][1], dy, 0.3, 'caption shift');
        near(line(d, 'Second row B')[0][1] - line(t0, 'Second row B')[0][1], dy, 0.3, 'row B shift');
        assert.deepEqual(line(d, 'Neighbour cell stays'), line(t0, 'Neighbour cell stays'), 'neighbour cell moved');
        assert.deepEqual(line(d, 'page 1'), line(t0, 'page 1'), 'footer moved');
        const cell = d.lines.filter(l => l[0][0] < 100 && l[0][1] < 100 + dy - 8 && !['Second row A', 'Caption below table'].includes(l[1]));
        assert.equal(cell.map(l => l[1]).join(' ').replace(/\s+/g, ' ').trim(), LONG, JSON.stringify(cell.map(l => l[1])));
        assert.ok(Math.max(...cell.map(l => l[0][2])) <= 200, 'the cell text stays inside its cell');
        const hor = r => r.paths.filter(p => p.rect[3] - p.rect[1] < 1).map(p => p.rect[1]).sort((a, b) => a - b);
        const [h0, h1] = [hor(t0), hor(d)];
        assert.ok(h1.some(y => Math.abs(y - (100 + dy)) < 0.6), `the lower rule of the row moved with it: before ${h0}, after ${h1}`);
        return `rows below moved ${dy.toFixed(1)} pt; rules ${h0} -> ${h1}`;
      });
      await closeDoc();

      const merged = await openDoc('p10_merged.pdf');
      // P12-3 reads merged cells: their row grows too, but only with both consents.
      await run('P10 merged cell asks for room below, with nothing changed before consent', async () => {
        await openCell(); await typeLong();
        if (await $('#ipgrowbox').isVisible()) await $('#ipgrowbox').check();
        const code = await until('refusal by name', () => F.evaluate(() => { const c = S.draft?.refusal?.code; return c && c !== 'growth_needs_permission' ? c : null; }), 20000);
        assert.equal(code, 'table_growth_unsupported');
        assert.ok(await $('#ipsave').isDisabled(), 'Apply must be disabled');
        await until('Make room below is offered', () => $('#ipmovebelow').isVisible(), 20000); // ticking the box prepares once more
        assert.equal(await rev(), 0, 'no edit was recorded');
        assert.equal(await sha(merged.dst), merged.hash);
        const out = read(await exportTo('p10_merged_out.pdf', 'Export anyway')), m0 = read(merged.dst);
        assert.deepEqual(out.lines, m0.lines, 'exported text differs from the source'); assert.deepEqual(out.paths, m0.paths, 'rules differ');
        return `${code}; export equals the source`;
      });
      await closeDoc();
    }
  } catch (e) {
    results.push({ name: 'harness', status: 'FAIL' }); console.log(`FAIL harness - ${String(e?.stack ?? e).split('\n').slice(0, 3).join(' | ')}`);
  } finally {
    stop(); await browser?.close().catch(() => {});
    if (args.includes('--keep')) console.log(`kept ${root}`); else await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
    clearTimeout(deadline);
  }
  const c = s => results.filter(r => r.status === s).length;
  console.log(`\n${c('PASS')} PASS, ${c('FAIL')} FAIL, ${c('N/A')} N/A`);
  process.exitCode = c('FAIL') ? 1 : 0;
}
main();
