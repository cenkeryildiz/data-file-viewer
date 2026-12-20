#!/usr/bin/env node
// Comments on real PDFs, on the user's path: the packaged extension in a hidden VS Code.
//
// Usage (repo root):  DFV_COMMENT_PDFS="<abs path>\n<abs path>" node test/vsix_smoke/pdf_comments.mjs <vsix>
// Env: DFV_COMMENT_PDFS (newline-separated absolute paths; each is COPIED to a temp folder, the original is never opened),
//      DFV_COMMENT_LABELS (optional newline-separated labels in the same order, e.g. "ordinary #1"; default "pdf1"),
//      DFV_REF_PYTHON (PyMuPDF + numpy), DFV_SMOKE_TIMEOUT_MS, DFV_CODE_CLI, DFV_VSCODE_EXECUTABLE.
//
// Per PDF, in Annotate: (a) Note with no selection, a click on an empty spot and on a text spot of pages 1 and 2, non-ASCII text;
// (b) a double-clicked word, then Note; (c) a highlight in a non-default colour; (d) the comments list shows every one with its text;
// (e) one note edited and another deleted in the list; (f) Export, then the exported copy is read back with PyMuPDF (annotations,
// positions near the clicks, page content unchanged) and opened in the viewer (list + screenshot).
// Private page text is never printed: only counts, coordinates and viewer messages. Screenshots go to --shots (default /tmp/dfvp-shots/comments).
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import net from 'node:net';
import { spawn, execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { codeCli, vscodeExecutable, vsixManifest } from './helpers.mjs';

const { chromium } = createRequire(import.meta.url)('playwright');
const args = process.argv.slice(2);
const opt = n => { const i = args.indexOf(n); return i < 0 ? undefined : args[i + 1]; };
const vsix = path.resolve(args.find((a, i) => !a.startsWith('--') && args[i - 1] !== '--shots') ?? '');
const timeout = +(process.env.DFV_SMOKE_TIMEOUT_MS || 60000);
const sleep = ms => new Promise(r => setTimeout(r, ms));
const pdfs = (process.env.DFV_COMMENT_PDFS || '').split('\n').map(s => s.trim()).filter(Boolean);
const labels = (process.env.DFV_COMMENT_LABELS || '').split('\n').map(s => s.trim());
const python = process.env.DFV_REF_PYTHON || '/Users/macc/miniforge3/envs/myproject/bin/python';
const shotsDir = path.resolve(opt('--shots') ?? '/tmp/dfvp-shots/comments');
const TEXTS = ['Şğüİ çöı — ünï ✓ 日本', 'Ünïcode ıİ ß “quoted” — 2', 'Ælfred Ørsted ñ ½', 'Пример ✓ ünï', 'Last one ğ'];
const EDITED = 'Düzenlendi ✓ ş — edited';

// ---- PyMuPDF helper: one script, JSON in/out. Prints no page text except inside the JSON this process reads. ----
const PY = `
import sys, json, pymupdf
cmd, path = sys.argv[1], sys.argv[2]
d = pymupdf.open(path)
if cmd == 'info':
    out = {'pages': len(d), 'encrypted': d.is_encrypted, 'sizes': [[p.rect.width, p.rect.height] for p in d], 'words': []}
    for i in range(min(2, len(d))):
        p = d[i]
        ws = [[w[0], w[1], w[2], w[3], len(w[4])] for w in p.get_text('words') if sum(c.isalpha() for c in w[4]) >= 5 and w[4].isalpha() and w[3] - w[1] > 4]
        out['words'].append(ws)
    print(json.dumps(out))
elif cmd == 'annots':
    out = []
    for p in d:
        for a in p.annots() or []:
            out.append({'page': p.number, 'type': a.type[1], 'rect': list(a.rect), 'contents': a.info.get('content', ''),
                        'stroke': a.colors.get('stroke'), 'fill': a.colors.get('fill'), 'flags': a.flags,
                        'verts': [list(v) for v in (a.vertices or [])][:8]})
    text = ''.join(p.get_text() for p in d)
    print(json.dumps({'annots': out, 'pages': len(d), 'textlen': len(text), 'rects': [list(p.rect) for p in d]}))
elif cmd == 'diff':  # other path = export; page pixels without annotations must match, with annotations only differ near them
    import numpy as np
    e = pymupdf.open(sys.argv[3]); res = []
    for i in range(min(len(d), len(e))):
        a = d[i].get_pixmap(dpi=40, annots=False); b = e[i].get_pixmap(dpi=40, annots=False)
        if (a.width, a.height) != (b.width, b.height): res.append([i, 'size', 1.0]); continue
        x = np.frombuffer(a.samples, np.uint8).astype(int); y = np.frombuffer(b.samples, np.uint8).astype(int)
        res.append([i, 'pixels', float((np.abs(x - y) > 24).mean())])
    print(json.dumps(res))
`;
const py = (...a) => JSON.parse(execFileSync(python, ['-I', '-c', PY, ...a], { maxBuffer: 1 << 28, stdio: ['ignore', 'pipe', 'pipe'] }).toString());

/** Largest-gap point on a page, away from every word box (an "empty spot"). */
function emptySpot(W, H, boxes) {
  let best = null;
  for (let x = 20; x < W - 20; x += 12) for (let y = 20; y < H - 20; y += 12) {
    const d = Math.min(1e9, ...boxes.map(([x0, y0, x1, y1]) => Math.hypot(Math.max(x0 - x, 0, x - x1), Math.max(y0 - y, 0, y - y1))));
    if (!best || d > best.d) best = { x, y, d };
  }
  return best;
}
const centre = w => ({ x: (w[0] + w[2]) / 2, y: (w[1] + w[3]) / 2 });
const pick = (ws, frac, not = []) => {
  const ok = ws.filter(w => w[2] - w[0] > 20 && !not.some(n => !(w[2] < n[0] - 6 || w[0] > n[2] + 6 || w[3] < n[1] - 6 || w[1] > n[3] + 6)));
  return ok[Math.min(ok.length - 1, Math.floor(ok.length * frac))];
};

async function runOne(idx, src, label, shared) {
  const root = await fs.mkdtemp('/tmp/dfvp-c-');
  const user = path.join(root, 'user'), ws = path.join(root, 'ws');
  await fs.mkdir(path.join(user, 'User'), { recursive: true }); await fs.mkdir(ws);
  const copy = path.join(ws, `doc${idx}.pdf`), out = path.join(ws, `doc${idx}_exported.pdf`);
  await fs.copyFile(src, copy);
  await fs.writeFile(path.join(user, 'User', 'settings.json'), JSON.stringify({
    'workbench.startupEditor': 'none', 'security.workspace.trust.enabled': false, 'extensions.autoUpdate': false,
    'extensions.ignoreRecommendations': true, 'update.mode': 'none', 'telemetry.telemetryLevel': 'off',
    'files.simpleDialog.enable': true, 'window.dialogStyle': 'custom', 'window.confirmBeforeClose': 'never', 'files.hotExit': 'off',
    'workbench.editorAssociations': { '*.pdf': 'dataFileViewer.pdf' },
  }));
  const profileArgs = ['--user-data-dir', user, '--extensions-dir', shared];
  const env = { ...process.env }; delete env.ELECTRON_RUN_AS_NODE;
  const steps = []; let child, browser;
  const tag = `c${idx}`;
  const stop = () => { if (child?.pid) try { process.kill(-child.pid, 'SIGKILL'); } catch {} try { execFileSync('pkill', ['-9', '-f', root]); } catch {} };
  const deadline = setTimeout(() => { stop(); console.error(`${label}: deadline`); process.exit(1); }, 6 * 60000);
  const info = py('info', copy);
  const page = () => browser.contexts()[0]?.pages().at(-1);
  try {
    const probe = net.createServer(); await new Promise(r => probe.listen(0, '127.0.0.1', r));
    const port = probe.address().port; await new Promise(r => probe.close(r));
    child = spawn(vscodeExecutable(), [...profileArgs, `--remote-debugging-port=${port}`, '--disable-gpu', '--disable-workspace-trust',
      '--disable-extension', 'GitHub.copilot-chat', '--skip-welcome', '--skip-release-notes', '--disable-telemetry', '--new-window', ws],
    { env, detached: true, stdio: 'ignore' });
    for (let i = 0; i < 120 && !browser; i++) { try { browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 1000 }); } catch { await sleep(250); } }
    assert.ok(browser, 'VS Code debugging endpoint');
    const waitFor = async (what, fn, ms = timeout) => { for (const end = Date.now() + ms; Date.now() < end;) { const v = await fn().catch(() => undefined); if (v) return v; await sleep(200); } throw new Error(`timed out: ${what}`); };
    await waitFor('workbench', async () => page()?.locator('.monaco-workbench').count());
    await sleep(1500);
    const frames = () => page().frames().filter(f => f.url().includes('vscode-webview'));
    const known = new Set();
    const openPdf = async file => {
      execFileSync(codeCli(), [...profileArgs, '-r', file], { stdio: 'pipe', timeout: 30000 });
      const f = await waitFor('PDF webview', async () => { for (const f of frames()) if (!known.has(f.url()) && await f.locator('#export').count() && await f.locator('#pages').count()) return f; }, 90000);
      known.add(f.url());
      await f.evaluate(() => {
        window.__toasts = []; window.__apiErrs = [];
        new MutationObserver(() => { const t = document.getElementById('toast').textContent.trim(); if (t && window.__toasts.at(-1) !== t) window.__toasts.push(t); }).observe(document.getElementById('toast'), { childList: true, characterData: true, subtree: true });
        addEventListener('error', e => window.__apiErrs.push({ error: String(e.message).slice(0, 200) }));
        addEventListener('unhandledrejection', e => window.__apiErrs.push({ rejection: String(e.reason?.message ?? e.reason).slice(0, 200) }));
        const orig = api;
        api = async function (op, params, opts) {
          try { return await orig.call(this, op, params, opts); }
          catch (e) { window.__apiErrs.push({ op, code: e?.code, engine: e?.engineCode ?? e?.body?.code, reason: e?.body?.reason, msg: String(e?.message).slice(0, 120) }); throw e; }
        };
      });
      await waitFor('page 1 image', () => f.evaluate(() => !!document.querySelector('#page-0 img, #page-0 canvas')), 60000);
      return f;
    };
    const shot = async name => { await fs.mkdir(shotsDir, { recursive: true }); const p = path.join(shotsDir, `${tag}-${name}.png`); await page().screenshot({ path: p }).catch(() => {}); return p; };
    let F = await openPdf(copy);
    const $ = s => F.locator(s);
    if (await F.evaluate(() => S.doc?.info?.encrypted)) {
      assert.equal(await $('#markup-note').isHidden(), true, 'protected PDF exposes no note tool');
      steps.push({ name: 'protected PDF policy', ok: true, note: 'opened view-only' });
      return { label, pages: info.pages, encrypted: true, steps };
    }
    const until = (what, fn, ms) => waitFor(what, async () => (await fn()) || undefined, ms);
    const toasts = () => F.evaluate(() => window.__toasts.splice(0)).catch(() => []);
    const errs = () => F.evaluate(() => window.__apiErrs.splice(0)).catch(() => ['frame gone']);
    const editCount = async () => { const t = (await $('#editinfo').textContent().catch(() => '')) ?? ''; const m = t.match(/(\d+) verified edit/); return m ? +m[1] : /No edits/.test(t) ? 0 : -1; };
    const step = async (name, fn) => {
      try { const note = await fn(); steps.push({ name, ok: true, note }); console.log(`  PASS ${name}${note ? ' - ' + note : ''}`); return true; }
      catch (e) {
        const shotPath = await shot(name.replace(/\W+/g, '_'));
        const detail = { toasts: await toasts(), errs: await errs(), edits: await editCount(), shot: shotPath };
        steps.push({ name, ok: false, why: String(e.message).split('\n')[0], ...detail });
        console.log(`  FAIL ${name} - ${String(e.message).split('\n')[0]}\n       ${JSON.stringify(detail)}`);
        // Leave no dialog over the next step.
        await F.evaluate(() => { document.querySelectorAll('dialog[open]').forEach(d => d.close()); if (document.getElementById('markup-note')?.getAttribute('aria-pressed') === 'true') document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true })); }).catch(() => {});
        return false;
      }
    };
    console.log(`${label}: ${info.pages} page(s)${info.encrypted ? ', encrypted' : ''}, words p1 ${info.words[0]?.length ?? 0}, p2 ${info.words[1]?.length ?? 0}`);

    /** Screen position of page point (x,y pt from top-left) of 0-based page `i`, scrolled to the middle of the stage. */
    const onScreen = async (i, x, y) => {
      await until(`page ${i + 1} image`, () => F.evaluate(n => { document.getElementById(`page-${n}`)?.scrollIntoView({ block: 'center' }); return !!document.querySelector(`#page-${n} img, #page-${n} canvas`); }, i), 30000);
      const [W, H] = info.sizes[i];
      await F.evaluate(([n, x, y, W, H]) => {
        const st = document.getElementById('stage'), wrap = document.getElementById(`page-${n}`);
        const r = wrap.getBoundingClientRect(), sr = st.getBoundingClientRect();
        st.scrollTop += (r.top + y * r.height / H) - (sr.top + sr.height / 2);
        st.scrollLeft += (r.left + x * r.width / W) - (sr.left + sr.width / 2);
      }, [i, x, y, W, H]);
      await sleep(250);
      const b = await $(`#page-${i}`).boundingBox();
      return { sx: b.x + x * b.width / W, sy: b.y + y * b.height / H, scale: b.width / W };
    };
    const waitDialog = async () => { await until('note dialog opens', () => F.evaluate(() => document.getElementById('selection-note').open), 6000); };
    /** Fill the open note dialog like a user (insertText: no per-key events needed for non-ASCII), press Apply. */
    const applyNote = async text => {
      const before = await editCount();
      await $('#selection-note-source').focus(); await page().keyboard.insertText(text);
      assert.equal(await $('#selection-note-source').inputValue(), text, 'typed text reached the box');
      await until('Apply enabled', async () => !(await $('#selection-note-apply').isDisabled()), 5000).catch(async () => { throw new Error(`Apply stayed disabled: "${(await $('#selection-note-status').textContent())?.trim()}"`); });
      await $('#selection-note-apply').click();
      await until('note applied', async () => !(await F.evaluate(() => document.getElementById('selection-note').open)), 20000).catch(async () => { throw new Error(`dialog stayed open: "${(await $('#selection-note-status').textContent())?.trim()}"`); });
      await until('edit counted', async () => (await editCount()) === before + 1, 10000).catch(async () => { throw new Error(`edit count ${before} -> ${await editCount()}`); });
    };
    const placed = [];   // {kind, page, x, y, text, word?}
    const tabAnnotate = async () => {
      const tab = $('[data-workspace-tab="annotate"]');
      if (await tab.getAttribute('aria-pressed') !== 'true') await tab.click({ timeout: 10000 });
    };
    await tabAnnotate();

    const pageCount = Math.min(2, info.pages);
    const used = [[], []];
    const spots = [];
    for (let i = 0; i < pageCount; i++) {
      const ws_ = info.words[i] ?? [];
      const w = pick(ws_, 0.3);
      if (w) used[i].push(w);
      spots.push({ page: i, empty: emptySpot(info.sizes[i][0], info.sizes[i][1], ws_.map(w => w.slice(0, 4))), text: w ? centre(w) : null });
    }
    // ---- (a) notes with no selection ----
    let n = 0;
    for (const s of spots) for (const kind of ['empty', 'text']) {
      const at = s[kind]; if (!at) { steps.push({ name: `a: ${kind} spot page ${s.page + 1}`, ok: true, note: 'no text on this page, skipped' }); continue; }
      const text = TEXTS[n++ % TEXTS.length];
      await step(`a: note at ${kind} spot, page ${s.page + 1}`, async () => {
        await tabAnnotate();
        const p = await onScreen(s.page, at.x, at.y);
        await $('#markup-note').click();
        assert.equal(await $('#markup-note').getAttribute('aria-pressed'), 'true', 'Note button shows it waits for a click on the page');
        await page().mouse.click(p.sx, p.sy);
        await waitDialog();
        await applyNote(text);
        placed.push({ kind: 'point', page: s.page, x: at.x, y: at.y, text });
      });
    }
    // ---- (b) note on a double-clicked word ----
    const dbl = async (i, w) => {
      const c = centre(w), p = await onScreen(i, c.x, c.y);
      await page().mouse.dblclick(p.sx, p.sy);
      await until('selection held', () => F.evaluate(i => SEL.page === i && !!SEL.range, i), 8000);
    };
    const wordB = pick(info.words[0] ?? [], 0.6, used[0]); if (wordB) used[0].push(wordB);
    if (wordB) await step('b: note on a double-clicked word, page 1', async () => {
      await dbl(0, wordB);
      await until('Note offered for the selection', async () => /selected text/i.test((await $('#markup-note').getAttribute('title')) ?? ''), 5000);
      await $('#markup-note').click();
      await waitDialog();
      const text = TEXTS[n++ % TEXTS.length]; await applyNote(text);
      placed.push({ kind: 'word', page: 0, word: wordB, text });
    }); else steps.push({ name: 'b: word note', ok: true, note: 'no text, skipped' });
    // ---- (c) highlight, non-default colour ----
    const wordC = pick(info.words[0] ?? [], 0.85, used[0]);
    if (wordC) await step('c: highlight in a non-default colour, page 1', async () => {
      await dbl(0, wordC);
      const before = await editCount();
      await $('#markup-menu-toggle').click(); await $('#markgroup [data-color="3"]').click();
      await until('highlight counted', async () => (await editCount()) === before + 1, 20000);
      placed.push({ kind: 'highlight', page: 0, word: wordC });
    }); else steps.push({ name: 'c: highlight', ok: true, note: 'no text, skipped' });

    // ---- (d) the comments list ----
    const openNotes = async () => {
      if (await F.evaluate(() => document.getElementById('notes').classList.contains('hidden'))) await $('#notes-toggle').click();
      await until('comments panel', () => F.evaluate(() => !document.getElementById('notes').classList.contains('hidden')));
    };
    const rowTexts = () => F.evaluate(() => [...document.querySelectorAll('#notes .note')].map(r => ({ xref: +r.dataset.xref, page: +r.dataset.page, kind: r.querySelector('.nkind')?.textContent, body: r.querySelector('.nbody')?.textContent ?? '' })));
    await step('d: comments list shows every comment with its text', async () => {
      await openNotes();
      await until('list rows', async () => (await $('#notes .note').count()) === placed.length, 15000).catch(async () => { throw new Error(`list shows ${await $('#notes .note').count()} rows, expected ${placed.length}`); });
      const rows = await rowTexts();
      for (const p of placed.filter(p => p.text)) assert.ok(rows.some(r => r.body === p.text), `no row with the text of the ${p.kind} note on page ${p.page + 1}`);
      return `${rows.length} rows: ${rows.map(r => r.kind).join(', ')}`;
    });
    // ---- (e) edit one, delete another ----
    let deleted = null, edited = null;
    await step('e1: edit a note in the list', async () => {
      await openNotes();
      const target = placed.find(p => p.text); if (!target) return 'no notes to edit';
      const row = $('#notes .note').filter({ hasText: target.text }).first();
      await row.hover(); // the row's buttons appear on hover
      await row.locator('[data-act="edit"]').click();
      const area = row.locator('.nedit textarea'); await area.focus();
      await area.fill(''); await page().keyboard.insertText(EDITED);
      await row.locator('[data-act="save"]').click();
      await until('edited text listed', async () => (await rowTexts()).some(r => r.body === EDITED), 15000);
      assert.ok(!(await rowTexts()).some(r => r.body === target.text), 'old text still listed');
      target.text = EDITED; edited = target;
    });
    await step('e2: delete a note in the list', async () => {
      await openNotes();
      const target = placed.filter(p => p.text && p !== edited).at(-1); if (!target) return 'no second note to delete';
      const before = (await rowTexts()).length;
      const row = $('#notes .note').filter({ hasText: target.text }).first(); await row.hover();
      await row.locator('[data-act="del"]').click();
      const dlg = page().locator('.monaco-dialog-box');
      await until('delete confirmation', async () => (await dlg.count()) > 0, 8000);
      await dlg.getByRole('button', { name: 'Delete' }).click();
      await until('row removed', async () => (await rowTexts()).length === before - 1, 15000);
      assert.ok(!(await rowTexts()).some(r => r.body === target.text), 'deleted text still listed');
      deleted = target; placed.splice(placed.indexOf(target), 1);
    });
    await shot('before-export');

    // ---- (f) export, read back ----
    let exported = false;
    await step('f1: Export writes a copy', async () => {
      await $('#export').click();
      const box = page().locator('.quick-input-widget input.input').first();
      await until('export dialog', async () => (await box.count()) && await box.isVisible(), 15000);
      await box.fill(out); await page().keyboard.press('Enter');
      await until('exported file', async () => (await fs.stat(out).catch(() => null))?.size > 0, 60000);
      await sleep(1500); exported = true;
    });
    if (exported) {
      let back = null;
      await step('f2: exported copy holds the comments where they were placed', async () => {
        back = py('annots', out);
        assert.equal(back.pages, info.pages, 'page count');
        const notes = back.annots.filter(a => !['Link', 'Popup', 'Widget'].includes(a.type));
        assert.equal(notes.length, placed.length, `${notes.length} annotations in the copy, expected ${placed.length}: ${notes.map(a => a.type).join(',')}`);
        const dist = (r, x, y) => Math.hypot(Math.max(r[0] - x, 0, x - r[2]), Math.max(r[1] - y, 0, y - r[3]));
        const moves = [];
        for (const p of placed) {
          const cands = notes.filter(a => a.page === p.page);
          if (p.kind === 'highlight') {
            const w = p.word, a = cands.find(a => a.type === 'Highlight' && dist(a.rect, (w[0] + w[2]) / 2, (w[1] + w[3]) / 2) < 3);
            assert.ok(a, 'highlight over the word'); assert.notDeepEqual(a.stroke?.map(v => +v.toFixed(2)), [1, 1, 0], 'highlight keeps its non-default colour');
          } else {
            const at = p.kind === 'point' ? { x: p.x, y: p.y } : centre(p.word);
            const a = cands.filter(a => a.contents === p.text).sort((a, b) => dist(a.rect, at.x, at.y) - dist(b.rect, at.x, at.y))[0];
            assert.ok(a, `annotation with the typed text of the ${p.kind} note, page ${p.page + 1}`);
            const d = dist(a.rect, at.x, at.y); moves.push(Math.round(d));
            assert.ok(d < 40, `${p.kind} note is ${Math.round(d)} pt from where it was placed`);
          }
        }
        assert.ok(!notes.some(a => deleted && a.contents === deleted.text), 'deleted note is gone');
        return `${notes.length} annotations, distances to the click ${JSON.stringify(moves)}`;
      });
      await step('f3: page content unchanged', async () => {
        const d = py('diff', copy, out).filter(r => r[2] > 0.002);
        assert.deepEqual(d, [], `pages differing without annotations: ${JSON.stringify(d)}`);
      });
      await step('f4: exported copy opens in the viewer and lists the comments', async () => {
        F = await openPdf(out);
        await tabAnnotate(); await $('#notes-toggle').click();
        await until('comments panel', () => F.evaluate(() => !document.getElementById('notes').classList.contains('hidden')));
        await until('rows', async () => (await $('#notes .note').count()) === placed.length, 20000).catch(async () => { throw new Error(`list shows ${await $('#notes .note').count()} rows, expected ${placed.length}`); });
        const rows = await rowTexts();
        for (const p of placed.filter(p => p.text)) assert.ok(rows.some(r => r.body === p.text), `reopened list lacks the text of the ${p.kind} note`);
        await shot('reopened');
        return `${rows.length} rows`;
      });
    }
    await toasts();
    return { label, pages: info.pages, encrypted: info.encrypted, steps };
  } catch (e) {
    steps.push({ name: 'setup', ok: false, why: String(e.message).split('\n')[0] });
    console.log(`  FAIL setup - ${String(e.message).split('\n').slice(0, 5).join('\n')}`);
    await fs.mkdir(shotsDir, { recursive: true });
    await page()?.screenshot({ path: path.join(shotsDir, `${tag}-setup.png`) }).catch(() => {});
    return { label, pages: info.pages, encrypted: info.encrypted, steps };
  } finally {
    stop(); await browser?.close().catch(() => {});
    clearTimeout(deadline);
    await fs.rm(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  }
}

async function main() {
  assert.ok(pdfs.length, 'DFV_COMMENT_PDFS is empty');
  const manifest = vsixManifest(vsix);
  const shared = await fs.mkdtemp('/tmp/dfvp-cx-');
  const all = [];
  try {
    // One install, then a fresh profile per PDF (a clean VS Code and viewer each time).
    execFileSync(codeCli(), ['--user-data-dir', path.join(shared, 'u'), '--extensions-dir', path.join(shared, 'e'), '--install-extension', vsix, '--force'], { stdio: 'pipe', timeout: 120000 });
    console.log(`vsix ${path.basename(vsix)} (${manifest.publisher}.${manifest.name}@${manifest.version}); ${pdfs.length} PDF(s)`);
    for (const [i, src] of pdfs.entries()) {
      const label = labels[i] || `pdf${i + 1}`;
      console.log(`== ${label}`);
      all.push(await runOne(i + 1, src, label, path.join(shared, 'e')));
    }
  } finally { await fs.rm(shared, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 }); }
  console.log('\nSUMMARY');
  for (const r of all) console.log(`${r.steps.every(s => s.ok) ? 'PASS' : 'FAIL'} ${r.label}: ${r.steps.filter(s => !s.ok).map(s => s.name).join('; ') || 'all steps'}`);
  await fs.mkdir(shotsDir, { recursive: true });
  await fs.writeFile(path.join(shotsDir, 'results.json'), JSON.stringify(all, null, 1));
  process.exitCode = all.every(r => r.steps.every(s => s.ok)) ? 0 : 1;
}
main();
