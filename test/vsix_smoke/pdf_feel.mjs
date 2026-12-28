// What a person waits for in the packaged editor, from the click or key to the frame that shows the answer.
//   FEEL=a.pdf:b.pdf node test/vsix_smoke/pdf_feel.mjs OUT.vsix      prints median, slowest 5% and samples per action; judges no limit
import assert from 'node:assert/strict';
import path from 'node:path';
import { packagedSmoke } from './pdf_packaged_editor.mjs';

const files = process.env.FEEL?.split(':') ?? [];
assert.ok(files.length, 'FEEL names the PDFs to time');
const N = +(process.env.FEEL_SAMPLES ?? 20), WORD = process.env.FEEL_WORD ?? 'liquidity', all = {};
const add = (what, ms) => (all[what] ??= []).push(ms);
const line = ([what, v]) => { const s = [...v].sort((a, b) => a - b), q = p => Math.round(s[Math.min(s.length - 1, Math.ceil(p * s.length) - 1)]); return `${what}: median ${q(0.5)} ms, 95% ${q(0.95)} ms, slowest ${q(1)} ms (${s.length})`; };

await packagedSmoke(['FEEL'], 'fixtures/make_p11_p13_fixtures.py', 'pdf_tags_read.py', async h => {
  const { page, until } = h;
  /** In the page: remember when the next `type` event comes, then the first frame after it in which `done` holds. */
  const arm = (type, done, arg, slot = '__wait') => h.frame.evaluate(([type, done, arg, slot]) => {
    const test = eval(`(${done})`);
    window[slot] = new Promise(ok => document.addEventListener(type, ev => {
      const t = window.__t = ev.timeStamp, end = performance.now() + 30000;
      const look = () => { if (test(arg)) requestAnimationFrame(() => ok(performance.now() - t)); else if (performance.now() > end) ok(-1); else requestAnimationFrame(look); };
      requestAnimationFrame(look);
    }, { capture: true, once: true }));
  }, [type, String(done), arg, slot]);
  const took = async (what, slot = '__wait') => { const ms = await h.frame.evaluate(slot => window[slot], slot); if (ms < 0) assert.fail(`${what}: no answer in 30 s; ${await h.frame.evaluate(() => JSON.stringify({ was: window.__rev, now: S.revision, toast: document.getElementById('toast').textContent, same: window.__old === document.querySelector(`#page-${window.__page ?? 0} > img`), imgs: document.querySelectorAll(`#page-${window.__page ?? 0} > img`).length }))}`); add(what, ms); return ms; };
  /** Every page picture on screen has a pixel for each screen pixel and is of the current revision. */
  const sharp = () => {
    const stage = document.querySelector('#stage').getBoundingClientRect(), seen = e => { const b = e.getBoundingClientRect(); return b.width > 0 && b.right > stage.left && b.left < stage.right && b.bottom > stage.top + 1 && b.top < stage.bottom - 1; };
    const ratio = i => i?.naturalWidth && i.complete ? i.naturalWidth / (i.getBoundingClientRect().width * devicePixelRatio) : 0, parts = [];
    for (const w of document.querySelectorAll('#pages > *')) {
      if (!/^page-\d+$/.test(w.id) || !seen(w)) continue;
      const cells = [...w.querySelectorAll(':scope > .tiles > .tile')].filter(seen);
      parts.push(...(cells.length ? cells.map(c => ratio(c.querySelector('img'))) : [ratio(w.querySelector(':scope > img'))]));
    }
    return parts.length > 0 && Math.min(...parts) >= 0.99;
  };
  const picture = () => h.frame.evaluate(() => { window.__old = document.querySelector(`#page-${window.__page ?? 0} > img`); window.__rev = S.revision; });
  const redrawn = () => { const i = document.querySelector(`#page-${window.__page ?? 0} > img`); return S.revision !== window.__rev && i && i !== window.__old && i.complete && i.naturalWidth > 0; };

  let P; // edits and highlights are timed on the third page: a first page is often a title
  const goTo = async () => {
    P = await h.frame.evaluate(() => { window.__page = Math.min(2, S.doc.pages.length - 1); document.getElementById(`page-${window.__page}`).scrollIntoView(); return window.__page; });
    await until('a sharp page', () => h.frame.evaluate(sharp), 30000);
  };
  for (const [n, file] of files.entries()) {
    const name = `feel${n}.pdf`;
    await h.run(`FEEL file ${n}, open, jump and search`, async () => {
      await h.openDoc(file, name);
      try {
        await until('a sharp first page', () => h.frame.evaluate(sharp), 30000);
        const pages = await h.frame.evaluate(() => S.doc.pages.length);
        for (let i = 0; i < Math.min(N, pages - 1); i++) {
          const to = Math.round((i + 1) * (pages - 1) / Math.min(N, pages - 1));
          await arm('feel-jump', sharp);
          await h.frame.evaluate(to => { document.dispatchEvent(new Event('feel-jump')); document.getElementById(`page-${to}`).scrollIntoView(); }, to);
          await took('jump to a page until it is sharp');
        }
        await h.frame.evaluate(() => document.getElementById('page-0').scrollIntoView());
        await until('page 1 again', () => h.frame.evaluate(sharp));
        // An ordinary scroll: one wheel step at a time.
        const box = await h.$('#stage').boundingBox(); await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
        for (let i = 0; i < N; i++) { await arm('wheel', sharp); await page.mouse.wheel(0, 240); await took('one wheel step until the page is sharp'); }
        await h.frame.evaluate(() => { if (!document.getElementById('document-finder').open) document.getElementById('find-toggle').click(); }); // what Command-F does; the key needs the focus
        await arm('input', () => document.querySelectorAll('#search-results button').length > 0 || /^no matching text/i.test(document.getElementById('find-status').textContent));
        await h.$('#find-query').fill(WORD); await took('first search result after typing');
        const t = Date.now(); await until('search ends', () => h.frame.evaluate(() => /searched (\d+) of \1\b|^no matching text/i.test(document.getElementById('find-status').textContent)), 60000);
        add(`rest of the whole search, ${pages} pages`, Date.now() - t);
        await h.closeFind();
      } finally { await h.closeDoc(); }
    });
    await h.run(`FEEL file ${n}, open again`, async () => {
      for (let i = 0; i < 5; i++) {
        // From a click in the Explorer to page 1's picture.
        const row = page.locator('.explorer-folders-view .monaco-list-row').filter({ hasText: name });
        await until('the file is listed', async () => { if (await row.count()) return true; await page.locator('.activitybar a[aria-label^="Explorer"]').click(); }, 20000);
        await new Promise(r => setTimeout(r, 500)); await row.click({ trial: true });
        const from = Date.now(); await row.click();
        let shown = null; // asked about every 10 ms
        for (const end = from + 20000; !shown && Date.now() < end; await new Promise(r => setTimeout(r, 10)))
          for (const f of page.frames().filter(f => f.url().includes('vscode-webview')))
            shown ||= await f.evaluate(n => { const i = typeof S !== 'undefined' && S.doc?.name === n && document.querySelector('#page-0 > img'); return i && i.complete && i.naturalWidth ? Date.now() : null; }, name).catch(() => null);
        assert.ok(shown, 'page 1 did not show in 20 s');
        add('open again, from the click to the first page picture', shown - from);
        await h.closeDoc();
      }
      if (await page.locator('.part.sidebar').isVisible()) await page.locator('.activitybar a[aria-label^="Explorer"]').click();
      await page.mouse.move(700, 450); // off the icon: its tooltip covers the tab
    });
    await h.run(`FEEL file ${n}, edit`, async () => {
      await h.openDoc(file, name);
      try {
        await h.tab('edit'); await h.pageReady(); await goTo(); await until('run boxes', () => h.$(`#page-${P} .tspan`).count());
        // The first run long enough to be running text.
        const keys = await h.frame.evaluate(() => [...document.querySelectorAll(`#page-${window.__page} .tspan`)].flatMap((t, i) => t.title.split(' ').length > 7 ? [i] : []));
        let key; // the first such run that takes one more letter
        const openRun = async () => { await h.$(`#page-${P} .tspan`).nth(key).click(); await until('editor', () => h.$('#editor .iptext').count(), 20000); await until('first preview', () => h.frame.evaluate(() => S.draft && draftReady(S.draft)), 20000); };
        const ready = () => S.draft && S.draft.gen > window.__gen && draftReady(S.draft);
        const answered = () => S.draft && S.draft.gen > window.__gen && S.draft.answered === S.draft.gen;
        for (key of keys.slice(0, 12)) {
          await openRun(); await h.$('#editor .iptext').press('Meta+ArrowDown');
          await h.frame.evaluate(() => { window.__gen = S.draft.gen; });
          await page.keyboard.press('a'); await until('an answer', () => h.frame.evaluate(answered), 20000);
          const refused = await h.frame.evaluate(() => S.draft.refusal?.code ?? null);
          await page.keyboard.press('Backspace');
          if (!refused) break;
          console.log(`     run ${key} refuses another letter: ${refused}`); await page.keyboard.press('Escape'); await page.keyboard.press('Escape'); key = undefined;
        }
        assert.ok(key !== undefined, 'no run on the page takes another letter');
        await until('settled', () => h.frame.evaluate(() => S.draft && S.draft.answered === S.draft.gen), 20000);
        for (let i = 0; i < N; i++) {
          await h.frame.evaluate(() => { window.__text = document.querySelector('#editor .iptext').innerText; window.__gen = S.draft.gen; });
          await arm('keydown', () => document.querySelector('#editor .iptext').innerText !== window.__text);
          await page.keyboard.press(i % 2 ? 'Backspace' : 'a'); await took('typed letter appears');
          const t = await h.frame.evaluate(([ready]) => new Promise(ok => { const test = eval(`(${ready})`), from = window.__t; const look = () => test() ? ok(performance.now() - from) : performance.now() - from > 30000 ? ok(-1) : requestAnimationFrame(look); look(); }), [String(ready)]);
          assert.ok(t >= 0, 'no preview in 30 s'); add('typed letter until its preview shows', t);
        }
        for (let i = 0; i < Math.ceil(N / 2); i++) {
          if (!(await h.$('#editor .iptext').count())) await openRun();
          await h.$('#editor .iptext').press('Meta+ArrowDown'); await page.keyboard.press('a');
          await until('preview', () => h.frame.evaluate(() => S.draft && draftReady(S.draft) && draftDirty(S.draft)), 20000);
          for (const [button, what] of [['#ipsave', 'Apply until the page shows it'], ['#undo', 'Undo until the page shows it'], ['#redo', 'Redo until the page shows it'], ['#undo', 'Undo until the page shows it']]) {
            await until(`${button} is live`, async () => !(await h.$(button).isDisabled()), 10000);
            await picture(); await arm('click', redrawn); await h.$(button).click(); await took(what);
          }
        }
      } finally { await h.closeDoc(); }
    });
    await h.run(`FEEL file ${n}, highlight`, async () => {
      await h.openDoc(file, name);
      try {
        await h.tab('annotate'); await h.pageReady(); await goTo();
        // In highlight mode every drag over text marks it.
        await h.$('#markup-toggle').click();
        const b = await h.$(`#page-${P}`).boundingBox(), spans = await h.frame.evaluate(async P => { const r = await dfvRequest('get_page_text', { page_no: P }); return r.spans.filter(s => s.text.trim().length > 25).map(s => s.bbox.map((v, i) => v / (i % 2 ? r.height : r.width))); }, P);
        for (const s of spans.slice(0, N)) {
          const y = b.y + (s[1] + s[3]) / 2 * b.height; if (y > b.y + b.height || y > 700 || y < 140) continue;
          await picture(); await arm('pointerup', redrawn);
          await arm('pointerup', () => { const i = document.querySelector(`#page-${window.__page} > img`); return document.querySelector('.markband') || (S.revision !== window.__rev && i !== window.__old && i?.complete && i.naturalWidth > 0); }, undefined, '__colour');
          await h.drag([b.x + s[0] * b.width + 3, y], [b.x + (s[0] * 0.5 + s[2] * 0.5) * b.width, y]);
          await took('finished drag until the highlight shows', '__colour'); await took('finished drag until the saved page shows it');
        }
      } finally { await h.closeDoc(); }
    });
  }
  console.log(Object.entries(all).map(line).join('\n'));
});
