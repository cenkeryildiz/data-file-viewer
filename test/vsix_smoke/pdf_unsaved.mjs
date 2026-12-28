#!/usr/bin/env node
// Closing with changes that were not applied, alignment, and text that follows a picture: node test/vsix_smoke/pdf_unsaved.mjs <candidate.vsix> [--only CLOSE,ALIGN,BELOW]
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import { packagedSmoke, near } from './pdf_packaged_editor.mjs';

const sleep = ms => new Promise(r => setTimeout(r, ms));

await packagedSmoke(['CLOSE', 'ALIGN', 'BELOW'], 'fixtures/make_p11_p13_fixtures.py', 'pdf_reflow_read.py', async h => {
  const { $, group, run, until, openDoc, closeDoc, tab, pageReady, read, openAt, typeIn, rev, exportTo, point, settle, at, drag, linePanel } = h;
  let n = 0;
  const title = doc => h.page.locator('.tab').filter({ hasText: doc.name });
  const dirty = async doc => /\bdirty\b/.test(await title(doc).first().getAttribute('class'));
  const dialog = () => h.page.locator('.monaco-dialog-box');
  const onDoc = (name, file, fn) => run(name, async () => {
    const doc = await openDoc(file, `u${++n}.pdf`);
    try { return await fn(doc, read(doc.dst)[0]); } finally { if (await dialog().count()) await h.page.keyboard.press('Escape');
      if (await title(doc).count()) await closeDoc(); else assert.deepEqual(await fs.readFile(doc.dst), await fs.readFile(doc.original), 'the opened original changed'); }
  });
  const pick = async (x, y) => { await tab('edit'); await pageReady(); await h.page.mouse.click(...await at(x, y)); await until('picture selected', () => $('.obj-sel').count()); };
  const ready = () => until('preview ready', () => h.frame.evaluate(() => { const b = [...document.querySelectorAll('.obj-bar button')].find(b => b.textContent === 'Apply'); return b && !b.disabled; }), 20000);
  const shrink = async () => { const b = await $('.obj-sel [data-h="se"]').boundingBox(), c = [b.x + b.width / 2, b.y + b.height / 2], w = (await $('#page-0').boundingBox()).width / 400; await drag(c, [c[0] - 40 * w, c[1] - 20 * w]); await ready(); };
  const button = name => $('.obj-bar button').filter({ hasText: new RegExp(`^${name}$`) }).click();
  const closing = async doc => {
    await title(doc).first().click(); await h.page.keyboard.press('Meta+w');
    await until('the save question', () => dialog().count(), 10000);
  };
  const saveTo = async out => {
    const file = path.join(path.dirname(n && current.dst), out), box = h.page.locator('.quick-input-widget input.input').first();
    await until('save dialog', async () => (await box.count()) && await box.isVisible(), 20000);
    await box.fill(file); await h.page.keyboard.press('Enter');
    await until(`saved ${out}`, async () => (await fs.stat(file).catch(() => null))?.size > 0, 20000); await sleep(800);
    return read(file)[0];
  };
  let current;
  const LINE = point(30, 76);
  const box = (d, i) => d.images[i][0];

  if (group('CLOSE')) {
    await onDoc('CLOSE a smaller picture that was not applied: the tab asks, Cancel keeps it, Save writes it', 'pictures.pdf', async (doc, before) => {
      current = doc; await pick(80, 80);
      assert.equal(await dirty(doc), false, 'selecting a picture marked the tab');
      await shrink();
      await until('the tab is marked', () => dirty(doc), 5000);
      assert.equal(await rev(), 0, 'the preview changed the document');
      await closing(doc); await dialog().getByRole('button', { name: 'Cancel' }).click();
      await until('question gone', async () => !(await dialog().count()), 5000);
      assert.equal(await $('.obj-preview').count(), 1, 'the preview is gone after Cancel');
      await closing(doc); await dialog().getByRole('button', { name: 'Save', exact: true }).click();
      const after = await saveTo(`saved${n}.pdf`);
      await until('the tab closes after the save', async () => !(await title(doc).count()), 15000);
      near(box(after, 0)[2] - box(after, 0)[0], 40, 1.5, 'saved picture width');
      near(box(before, 0)[2] - box(before, 0)[0], 80, .1, 'original picture width');
    });
    await onDoc('CLOSE the preview cancelled: the mark goes away and the tab closes without a question', 'pictures.pdf', async doc => {
      await pick(80, 80); await shrink();
      await until('the tab is marked', () => dirty(doc), 5000);
      await button('Cancel');
      await until('the mark is gone', async () => !(await dirty(doc)), 10000);
      assert.equal(await $('.obj-sel').count(), 1, 'the page was reloaded');
      await title(doc).first().click(); await h.page.keyboard.press('Meta+w');
      await until('closed without a question', async () => !(await title(doc).count()), 8000);
    });
    await onDoc("CLOSE typed text: the tab asks, Don't Save closes it, reopening shows the original", 'move.pdf', async doc => {
      assert.equal(await openAt(point(30, 46)), 'inplace');
      await sleep(1000); assert.equal(await dirty(doc), false, 'opening the editor marked the tab');
      await typeIn(t => t.replace(/^\w/, 'Z'));
      await until('the tab is marked', () => dirty(doc), 5000);
      await closing(doc); await dialog().getByRole('button', { name: "Don't Save" }).click();
      await until('closed', async () => !(await title(doc).count()), 15000);
      await openDoc(doc.original, doc.name); await sleep(1500);
      assert.equal(await dirty(doc), false, 'the reopened tab is marked'); assert.equal(await rev(), 0);
    });
    await onDoc('CLOSE typed text saved at once with Cmd+S: the copy holds it and the tab is clean', 'move.pdf', async (doc, before) => {
      current = doc; assert.equal(await openAt(point(30, 46)), 'inplace');
      const { orig } = await typeIn(t => t.replace(/^\w/, 'Z'));
      await until('the tab is marked', () => dirty(doc), 5000);
      await h.page.keyboard.press('Meta+s');
      const after = await saveTo(`saved${n}.pdf`);
      assert.notEqual(orig[0], 'Z'); assert.equal(after.words[0][4][0], 'Z', `saved ${after.words[0][4]}`);
      assert.equal(before.words.length, after.words.length);
      await until('the tab is clean', async () => !(await dirty(doc)), 10000);
    });
    await onDoc('CLOSE a line draft Save cannot apply: the save fails, says why, and the tab stays', 'he.pdf', async doc => {
      await linePanel(LINE);
      await $('#espan').fill('changed line');
      await until('the tab is marked', () => dirty(doc), 5000);
      await closing(doc); await dialog().getByRole('button', { name: 'Save', exact: true }).click();
      const said = await until('the reason', async () => { const t = [await dialog().allInnerTexts(), await h.page.locator('.notifications-toasts').allInnerTexts()].flat().join(' '); return /own buttons/.test(t) && t.replace(/\s+/g, ' '); }, 15000);
      if (await dialog().count()) await h.page.keyboard.press('Escape');
      assert.equal(await title(doc).count(), 1, 'the tab closed'); assert.equal(await $('#espan').inputValue(), 'changed line');
      return said.slice(0, 160);
    });
  }

  if (group('ALIGN')) {
    await onDoc('ALIGN one picture: Right then Middle in the text area, one Apply', 'pictures.pdf', async (doc, before) => {
      const xs = before.words.map(w => [w[0], w[2]]), ys = before.words.map(w => [w[1], w[3]]);
      const area = [Math.min(...xs.map(x => x[0])), Math.min(...ys.map(y => y[0])), Math.max(...xs.map(x => x[1])), Math.max(...ys.map(y => y[1]))];
      await pick(80, 80); await button('Align'); await button('Right'); await ready(); await button('Middle'); await ready();
      assert.equal(await rev(), 0); await button('Apply');
      await until('applied', async () => (await rev()) > 0, 20000); await sleep(500);
      const a = box(read(await exportTo(`out${n}.pdf`))[0], 0);
      near(a[2], area[2], 7, 'right edge'); // the text layer may count the row's last space
      near((a[1] + a[3]) / 2, (area[1] + area[3]) / 2, 2, 'middle'); near(a[2] - a[0], 80, .2, 'width');
    });
    await onDoc('ALIGN a picture just made smaller: Align from the preview, then Left', 'pictures.pdf', async (doc, before) => {
      await pick(80, 80); await shrink(); await button('Align'); await button('Left'); await ready(); await button('Apply');
      await until('applied', async () => (await rev()) > 0, 20000); await sleep(500);
      const a = box(read(await exportTo(`out${n}.pdf`))[0], 0);
      near(a[0], before.words[0][0], .3, 'left edge'); near(a[2] - a[0], 40, 1.5, 'width'); near(a[1], box(before, 0)[1], .3, 'top');
    });
    await onDoc('ALIGN two pictures: Centre and Middle with the first', 'pictures.pdf', async (doc, before) => {
      for (const [name, i] of [['Centre', 0], ['Middle', 1]]) {
        if (i) { await h.page.keyboard.press('Escape'); await $('#undo').click(); await until('undone', async () => (await rev()) > 1, 15000); await sleep(500); }
        await pick(80, 80);
        await h.page.keyboard.down('Shift'); await h.page.mouse.click(...await at(220, 180)); await h.page.keyboard.up('Shift');
        await until('two selected', async () => (await $('.obj-sel').count()) === 2, 8000);
        const r = await rev(); await button(name); await ready(); await button('Apply'); await until('applied', async () => (await rev()) > r, 20000); await sleep(500);
        const d = read(await exportTo(`out${n}${name}.pdf`))[0], mid = (b, k) => (b[k] + b[k + 2]) / 2;
        const first = d.images.find(m => Math.abs(m[0][2] - m[0][0] - 80) < .5)[0], second = d.images.find(m => Math.abs(m[0][2] - m[0][0] - 40) < .5)[0];
        near(mid(second, i), mid(first, i), .2, name);
        near(mid(second, 1 - i), mid(box(before, 1), 1 - i), .2, `${name}: the other direction`);
      }
    });
    await onDoc('ALIGN a paragraph while it is edited: Right with a typed change, one Apply', 'move.pdf', async (doc, before) => {
      assert.equal(await openAt(point(30, 46)), 'inplace');
      await typeIn(t => t.replace(/^\w/, 'Z'));
      await $('#properties [data-align="right"], #editor [data-align="right"]').first().click();
      await until('the tab is marked', () => dirty(doc), 5000);
      assert.equal(await settle(), null, 'the aligned paragraph was refused');
      await $('#ipsave').click(); await until('applied', async () => (await rev()) > 0, 20000); await sleep(500);
      const after = read(await exportTo(`out${n}.pdf`))[0], rows = d => { const m = new Map(); for (const w of d.words.filter(w => w[4] !== 'page' && w[4] !== '1')) m.set(Math.round(w[1]), Math.max(m.get(Math.round(w[1])) ?? 0, w[2])); return [...m.values()]; };
      const ends = rows(after); assert.ok(ends.length > 1); ends.forEach(e => near(e, ends[0], .6, `row ends ${ends}`));
      assert.ok(Math.max(...rows(before)) - Math.min(...rows(before)) > 1, 'the fixture was already set right');
      assert.equal(after.words.filter(w => w[4][0] === 'Z').length, 1);
    });
  }

  if (group('BELOW')) {
    const row = (d, word) => d.words.find(w => w[4] === word)[1];
    const apply = async () => { const r = await rev(); await button('Apply'); await until('applied', async () => (await rev()) > r, 20000); await sleep(500); };
    await onDoc('BELOW the rows follow a smaller picture, Undo puts both back, a deleted picture closes its gap', 'picture_below.pdf', async (doc, before) => {
      await pick(100, 110); await shrink();
      assert.equal(await $('.obj-bar button[aria-pressed="true"]').innerText(), 'Move text below');
      await apply();
      const small = read(await exportTo(`small${n}.pdf`))[0], up = box(before, 0)[3] - box(small, 0)[3];
      assert.ok(up > 15, `the picture is only ${up} shorter`);
      for (const w of ['first', 'second']) near(row(before, w) - row(small, w), up, .2, w);
      for (const w of ['above', '7']) near(row(before, w), row(small, w), .1, w);
      await h.page.keyboard.press('Escape'); await h.undoRestores(doc.original);
      await pick(100, 110); await $('.obj-bar button').filter({ hasText: /^Delete$/ }).click(); const r = await rev(); await h.answerModal('Delete'); await until('deleted', async () => (await rev()) > r, 20000); await sleep(500);
      const none = read(await exportTo(`none${n}.pdf`))[0]; assert.equal(none.images.length, 0);
      near(row(before, 'first') - row(none, 'first'), 80, .2, 'first row after the deletion');
    });
    await onDoc('BELOW switched off the rows stay, and the choice is kept', 'picture_below.pdf', async (doc, before) => {
      await pick(100, 110); await shrink(); await button('Move text below');
      await until('the choice shows', async () => (await $('.obj-bar button[aria-pressed="false"]').count()) === 1, 10000); await ready(); await apply();
      const small = read(await exportTo(`stay${n}.pdf`))[0]; assert.ok(box(small, 0)[3] < box(before, 0)[3] - 15);
      for (const w of ['above', 'first', 'second', '7']) near(row(before, w), row(small, w), .1, w);
      await shrink(); assert.equal(await $('.obj-bar button[aria-pressed="false"]').count(), 1); await button('Move text below');
      await until('on again', async () => (await $('.obj-bar button[aria-pressed="true"]').count()) === 1, 10000);
    });
  }
});
