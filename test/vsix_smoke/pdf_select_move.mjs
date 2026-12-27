#!/usr/bin/env node
// P13-1 and P13-4: node test/vsix_smoke/pdf_select_move.mjs <candidate.vsix> [--only MOVE,OBJECT,LOGICAL]
import assert from 'node:assert/strict';
import { packagedSmoke, near } from './pdf_packaged_editor.mjs';

const sleep = ms => new Promise(r => setTimeout(r, ms));

await packagedSmoke(['MOVE', 'OBJECT', 'LOGICAL'], 'fixtures/make_p11_p13_fixtures.py', 'pdf_reflow_read.py', async h => {
  const { $, group, run, until, openDoc, closeDoc, tab, pageReady, read, openAt, rev, exportTo, point, settle, undoRestores, digest,
    copied, find, closeFind, at, drag } = h;
  let n = 0;
  const onDoc = (name, file, fn) => run(name, async () => {
    const doc = await openDoc(file, `t${++n}.pdf`);
    try { return await fn(doc, read(doc.dst)); } finally { await closeDoc(); }
  });
  const exported = async () => { const out = await exportTo(`out${++n}.pdf`); return [out, read(out)[0]]; };
  const applied = async (action) => { const before = await rev(); await action(); await until('the change lands', async () => (await rev()) > before, 30000); await sleep(800); };

  // ================================ P13-1: move and resize ================================
  if (group('MOVE')) {
    const paragraph = d => d.words.filter(w => w[4] !== 'page' && w[4] !== '1');
    const rest = d => d.words.filter(w => w[4] === 'page' || w[4] === '1').map(w => w.slice(0, 5));
    const shifted = (before, after, dx, dy, tol = 0.2) => {
      const a = paragraph(before), b = paragraph(after);
      assert.deepEqual(b.map(w => w[4]), a.map(w => w[4]), 'the words or their rows changed');
      a.forEach((w, i) => { near(b[i][0] - w[0], dx, tol, `x of ${w[4]}`); near(b[i][1] - w[1], dy, tol, `y of ${w[4]}`); });
      assert.deepEqual(rest(after), rest(before), 'the footer moved');
      assert.deepEqual(after.graphics, before.graphics, 'graphics moved');
    };
    const open = async (x = 30, y = 46) => {
      assert.equal(await openAt(point(x, y)), 'inplace');
      await until('first preview', () => h.frame.evaluate(() => S.draft?.token && S.draft.readyGen === S.draft.gen));
    };
    const press = async (selector, key, times = 1) => { for (let i = 0; i < times; i++) await $(selector).press(key); };
    const moved = () => h.frame.evaluate(() => S.draft.move);

    await onDoc('MOVE by keyboard: nudge, Enter applies, export, undo', 'move.pdf', async (doc, [before]) => {
      await open();
      await press('#editor .ipmove', 'Shift+ArrowRight');
      await press('#editor .ipmove', 'ArrowDown', 5);
      assert.deepEqual(await moved(), [10, 5]);
      assert.equal(await settle({ room: false }), null);
      assert.equal(await rev(), 0, 'the preview changed the document');
      await applied(() => press('#editor .ipmove', 'Enter'));
      const [, after] = await exported(), once = await digest();
      shifted(before, after, 10, 5);
      await open(40, 51);
      await press('#editor .ipmove', 'ArrowRight');
      assert.equal(await settle({ room: false }), null, 'the moved paragraph cannot be moved again');
      await applied(() => press('#editor .ipmove', 'Enter'));
      const [, twice] = await exported();
      shifted(before, twice, 11, 5);
      await undoRestores(once);
    });
    await onDoc('MOVE Escape drops the move, a second Escape closes, nothing changes', 'move.pdf', async doc => {
      await open();
      await press('#editor .ipmove', 'ArrowDown', 3);
      assert.equal(await settle({ room: false }), null);
      await press('#editor .ipmove', 'Escape');
      assert.deepEqual(await moved(), [0, 0]);
      await press('#editor .ipmove', 'Escape');
      await until('editor closed', async () => !(await $('#editor').count()), 10000);
      assert.equal(await rev(), 0);
      const [out] = await exported();
      assert.deepEqual(read(out), read(doc.original));
    });
    await onDoc('MOVE by dragging the handle', 'move.pdf', async (doc, [before]) => {
      await open();
      const handle = await $('#editor .ipmove').boundingBox(), scale = (await $('#page-0').boundingBox()).width / 400;
      const from = [handle.x + handle.width / 2, handle.y + handle.height / 2];
      await drag(from, [from[0] + 24 * scale, from[1] + 6 * scale]);
      assert.equal(await settle({ room: false }), null);
      await applied(() => $('#ipsave').click());
      const [, after] = await exported();
      shifted(before, after, 24, 6, 1);
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
    await onDoc('MOVE resize by keyboard: narrower column, same size and words, undo', 'move.pdf', async (doc, [before]) => {
      await open();
      await press('#editor .ipsize', 'Shift+ArrowLeft', 4);
      assert.equal(await settle({ room: false }), null);
      await applied(() => press('#editor .ipsize', 'Enter'));
      const [, after] = await exported();
      assert.deepEqual(paragraph(after).map(w => w[4]), paragraph(before).map(w => w[4]));
      assert.ok(paragraph(after).every(w => w[2] <= 20 + 152 + 1), 'a row is wider than the new width');
      assert.ok(new Set(paragraph(after).map(w => Math.round(w[1]))).size > 4, 'the rows were not set again');
      assert.ok(after.glyphs.every(g => g.size === 12 || g.size === 10), 'the type size changed');
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
    await onDoc('MOVE onto other content is refused by name', 'move.pdf', async () => {
      await open();
      await press('#editor .ipmove', 'Shift+ArrowDown', 8);
      assert.equal(await settle({ room: false }), 'paragraph_obstacle');
      assert.ok(await $('#ipsave').isDisabled());
      assert.equal(await rev(), 0);
      await press('#editor .ipmove', 'Escape');
    });
    await onDoc('MOVE takes a link along; resizing that paragraph is refused', 'move_link.pdf', async (doc, [before]) => {
      await open();
      await press('#editor .ipsize', 'Shift+ArrowLeft', 4);
      assert.equal(await settle({ room: false }), 'paragraph_resize_annotation');
      assert.equal(await rev(), 0);
      await press('#editor .ipsize', 'Escape');
      await until('width restored', () => h.frame.evaluate(() => S.draft.width === null && !S.draft.pending), 10000);
      await press('#editor .ipmove', 'Shift+ArrowRight');
      assert.equal(await settle({ room: false }), null);
      await applied(() => press('#editor .ipmove', 'Enter'));
      const [, after] = await exported();
      near(after.links[0][0][0], before.links[0][0][0] + 10, 0.2, 'link x');
      near(after.links[0][0][1], before.links[0][0][1], 0.2, 'link y');
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
    await onDoc('MOVE of a paragraph drawn by a form is refused by name', 'move_form.pdf', async () => {
      await open();
      await press('#editor .ipmove', 'ArrowDown', 3);
      assert.equal(await settle({ room: false }), 'paragraph_move_form_unsupported');
      assert.equal(await rev(), 0);
      await press('#editor .ipmove', 'Escape');
    });
  }

  // ================================ P13-1: rendered object preview ================================
  if (group('OBJECT')) {
    await onDoc('OBJECT picture: preview, Escape, preview again, Enter commits what was shown, undo', 'picture.pdf', async (doc, [before]) => {
      await tab('edit'); await pageReady();
      await h.page.mouse.click(...await at(80, 80));
      await until('picture selected', () => $('.obj-sel').count());
      const nudge = async () => {
        await $('.obj-sel').first().press('Shift+ArrowRight');
        await until('rendered preview', () => h.frame.evaluate(() => document.querySelector('.obj-preview')?.naturalWidth > 0), 20000);
      };
      await nudge();
      assert.equal(await rev(), 0, 'the preview changed the document');
      await $('.obj-sel').first().press('Escape');
      await until('preview gone', async () => !(await $('.obj-preview').count()), 5000);
      assert.equal(await rev(), 0);
      await nudge();
      const shown = await $('.obj-preview').boundingBox(), page = await $('#page-0').boundingBox(), scale = 400 / page.width;
      const box = [(shown.x - page.x) * scale, (shown.y - page.y) * scale, (shown.x - page.x + shown.width) * scale, (shown.y - page.y + shown.height) * scale];
      await applied(() => $('.obj-sel').first().press('Enter'));
      const [, after] = await exported();
      const [was, is] = [before.images[0][0], after.images[0][0]];
      is.forEach((v, i) => near(v, was[i] + (i % 2 ? 0 : 10), 0.2, `image bbox ${i}`));
      assert.ok(box[0] <= is[0] + 1 && box[1] <= is[1] + 1 && box[2] >= is[2] - 1 && box[3] >= is[3] - 1, `the preview ${box} did not show where the picture went ${is}`);
      assert.equal(after.images[0][1], before.images[0][1], 'the picture data changed');
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
    await onDoc('OBJECT Rotate shows a preview that Cancel discards', 'picture.pdf', async doc => {
      await tab('edit'); await pageReady();
      await h.page.mouse.click(...await at(80, 80));
      await until('picture selected', () => $('.obj-sel').count());
      await $('.obj-bar button[aria-label^="Rotate 90"]').click();
      await until('rendered preview', () => $('.obj-preview').count(), 20000);
      await $('.obj-bar button[aria-label^="Discard the preview"]').click();
      await until('preview gone', async () => !(await $('.obj-preview').count()), 5000);
      assert.equal(await rev(), 0);
      const [out] = await exported();
      assert.deepEqual(read(out), read(doc.original));
    });
  }

  // ================================ P13-4: logical text ================================
  // words.pdf rows at 50, 64, 78 from the top: "an exam-" / "ple of a well-" / "known and well known", x from 20, 6 pt per character
  if (group('LOGICAL')) {
    const reading = async () => { await tab('annotate'); await pageReady(); };
    const selected = () => until('selection', () => h.frame.evaluate(() => !!SEL.range));
    const quad = (q, x0, x1, baseline, what) => { near(q[0], x0, 1.5, `${what} left`); near(q[2], x1, 1.5, `${what} right`); assert.ok(q[1] < baseline - 4 && q[3] > baseline - 4, `${what}: not on its row ${q}`); };
    const active = () => h.frame.evaluate(() => { const a = document.activeElement; return a?.id || a?.dataset?.workspaceTab || a?.tagName; });

    await onDoc('LOGICAL copy joins a broken word and keeps a compound hyphen', 'words.pdf', async () => {
      await reading();
      await drag(await at(21, 46), await at(141, 74));
      await selected();
      assert.equal(await copied(), 'an example of a well-known and well known');
    });
    await onDoc('LOGICAL search crosses rows, with highlight count and position', 'words.pdf', async () => {
      let found = await find('example');
      assert.equal(found.position, '1 of 1 matches', found.status);
      assert.equal(found.quads.length, 2, JSON.stringify(found.quads));
      quad(found.quads[0], 38, 68, 50, 'exam-');
      quad(found.quads[1], 20, 38, 64, 'ple');
      found = await find('well-known');
      assert.equal(found.results, 1);
      assert.equal(found.quads.length, 2, JSON.stringify(found.quads));
      quad(found.quads[1], 20, 50, 78, 'known');
      assert.equal((await find('wellknown')).results, 0, 'a compound matched without its hyphen');
      await $('#find-word').check();
      assert.equal((await find('exam')).results, 0, 'half a broken word matched as a whole word');
      await $('#find-word').uncheck();
      await closeFind();
    });
    await onDoc('LOGICAL right-to-left hits and copy follow logical order', 'rtl.pdf', async () => {
      // drawn: a b c space gimel bet alef; logical: "abc אבג"
      for (const [query, x0, x1] of [['אבג', 44, 62], ['א', 56, 62], ['ג', 44, 50]]) {
        const found = await find(query);
        assert.equal(found.results, 1, `${query}: ${found.status}`);
        near(Math.min(...found.quads.map(q => q[0])), x0, 1.5, `${query} left`);
        near(Math.max(...found.quads.map(q => q[2])), x1, 1.5, `${query} right`);
      }
      assert.equal((await find('גב')).results, 0, 'the visual order matched');
      await closeFind();
      await reading();
      await drag(await at(21, 46), await at(45, 46)); // to gimel, the logical end of the line
      await selected();
      assert.equal(await copied(), 'abc אבג');
    });
    await onDoc('LOGICAL Shift+arrows extend the selection, but not from a button', 'words.pdf', async () => {
      await reading();
      await h.page.mouse.dblclick(...await at(65, 74));
      await selected();
      assert.equal(await copied(), 'and');
      for (let i = 0; i < 5; i++) await $('body').press('Shift+ArrowRight');
      assert.equal(await copied(), 'and well');
      await $('body').press('Shift+ArrowLeft');
      assert.equal(await copied(), 'and wel');
      await $('[data-workspace-tab="annotate"]').press('Shift+ArrowRight');
      assert.equal(await copied(), 'and wel', 'an arrow on a button moved the selection');
    });
    await onDoc('LOGICAL focus returns after Find closes and after Export', 'words.pdf', async () => {
      await reading();
      for (const close of [() => $('#find-query').press('Escape'), () => $('#document-finder form button').click()]) {
        await $('[data-workspace-tab="annotate"]').focus();
        await $('[data-workspace-tab="annotate"]').press('Meta+f');
        await until('Find opens', () => h.frame.evaluate(() => document.getElementById('document-finder').open), 10000);
        await close();
        await until('Find closes', () => h.frame.evaluate(() => !document.getElementById('document-finder').open), 5000);
        assert.equal(await active(), 'annotate', 'focus did not return to where Find was opened');
      }
      await exported();
      await until('focus back on Export', async () => (await active()) === 'export', 5000);
    });
    await onDoc('LOGICAL Find fits a 320 px editor', 'words.pdf', async () => {
      const frame = await h.frame.frameElement();
      await frame.evaluate(e => { e.style.width = '320px'; });
      try {
        await until('320 px viewport', () => h.frame.evaluate(() => innerWidth <= 320), 5000);
        assert.equal((await find('known')).results, 2);
        const fit = await h.frame.evaluate(() => {
          const f = document.getElementById('document-finder'), box = f.getBoundingClientRect();
          const out = [...f.querySelectorAll('button, input, select')].filter(e => e.getClientRects().length)
            .filter(e => { const r = e.getBoundingClientRect(); return r.left < box.left - 1 || r.right > box.right + 1; }).map(e => e.id || e.textContent);
          return { left: box.left, right: box.right, width: innerWidth, overflow: f.scrollWidth - f.clientWidth, out };
        });
        assert.ok(fit.left >= -1 && fit.right <= fit.width + 1, `Find leaves the window: ${JSON.stringify(fit)}`);
        assert.ok(fit.overflow <= 1 && !fit.out.length, `Find content is cut off: ${JSON.stringify(fit)}`);
        await closeFind();
      } finally { await frame.evaluate(e => { e.style.width = ''; }); }
    });
  }
});
