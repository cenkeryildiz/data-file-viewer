#!/usr/bin/env node
// P12-1: node test/vsix_smoke/pdf_geometry.mjs <candidate.vsix> [--only ROTATE,CLIP]
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import { packagedSmoke, near } from './pdf_packaged_editor.mjs';

const row = p => {
  const found = p.rows.filter(r => r[4].startsWith('Quarterly'));
  assert.equal(found.length, 1, `edited row: ${JSON.stringify(p.rows)}`);
  return found[0];
};
/** Everything but the edited row is as in `before`, and that row reads `wanted` on its old baseline in source axes. */
function checkEdit(before, after, wanted, what) {
  const [x, y, dx, dy, text] = row(after), old = row(before);
  assert.equal(text, wanted, `${what}: row text`);
  near(x, old[0], 0.1, `${what}: row start`);
  near(y, old[1], 0.1, `${what}: baseline`);
  assert.deepEqual([dx, dy], [old[2], old[3]], `${what}: writing direction in source axes`);
  assert.deepEqual(after.boxes, before.boxes, `${what}: /Rotate, CropBox or UserUnit changed`);
  assert.deepEqual(after.rows.filter(r => !r[4].startsWith('Quarterly')), before.rows.filter(r => !r[4].startsWith('Quarterly')), `${what}: other lines changed`);
  assert.deepEqual(after.graphics, before.graphics, `${what}: graphics changed`);
  assert.equal(after.rest, before.rest, `${what}: pixels outside the edited row changed`);
  assert.notEqual(after.raster, before.raster, `${what}: the edit is invisible`);
}

await packagedSmoke(['ROTATE', 'CLIP'], 'fixtures/make_geometry_fixtures.py', 'pdf_reflow_read.py', async h => {
  const { $, group, run, until, openDoc, closeDoc, pageReady, read, openAt, typeIn, commit, tryEdit, assertEdited, rev, exportTo, edited, isOriginal, tab, copied } = h;
  /** The page's box once two readings agree: a fit-page refit (toolbar or panel change) can resize it between measuring and clicking. */
  const settledBox = () => {
    let last;
    return until('page size settles', async () => {
      const box = await $('#page-0').boundingBox(), size = `${box.width} ${box.height}`;
      if (size === last) return box;
      last = size;
    });
  };
  /** Click the page at the point where `word` is displayed (rotation and crop applied), not a chosen overlay element. */
  const clickWord = (state, word) => async () => {
    await pageReady();
    const at = state.shown[word];
    assert.ok(at, `${word} is not on the page`);
    const box = await settledBox();
    await $('#page-0').click({ position: { x: at[0] * box.width, y: at[1] * box.height }, timeout: 10000 });
  };
  const replace = async (state, word, next) => assertEdited(await tryEdit(clickWord(state, word), t => t.replace(word, next)), `${word} to ${next}`);

  for (const file of ['rot0', 'rot90', 'rot180', 'rot270', 'crop', 'unit', 'axis', 'sideways']) {
    if (!group('ROTATE')) break;
    await run(`ROTATE ${file}: replace a word, export, reopen, edit again`, async () => {
      const fixture = await openDoc(`${file}.pdf`), [before] = read(fixture.dst);
      let first;
      try {
        await replace(before, 'revenue', 'margins');
        first = await exportTo(`${file}-first.pdf`);
      } finally { await closeDoc(); }
      const [once] = read(first);
      checkEdit(before, once, 'Quarterly margins grew', 'first edit');
      await openDoc(first, `${file}-reopened.pdf`);
      try {
        await replace(once, 'grew', 'rose');
        const [twice] = read(await exportTo(`${file}-second.pdf`));
        checkEdit(before, twice, 'Quarterly margins rose', 'second edit');
      } finally { await closeDoc(); }
    });
  }

  // ---- DR-26: selection, edit box and overlay sit on the displayed text, at two zoom levels and after reopening ----
  /** `got` and `want` are [x0, y0, x1, y1] in CSS pixels: the ends agree along the reading direction, the middles across it. */
  const covers = (got, want, tol, what) => {
    const x = want[2] - want[0] > want[3] - want[1] ? 0 : 1, y = 1 - x, note = `${what}: ${got.map(Math.round)} against ${want.map(Math.round)}`;
    near(got[x], want[x], tol, `${note} start`);
    near(got[x + 2], want[x + 2], tol, `${note} end`);
    near((got[y] + got[y + 2]) / 2, (want[y] + want[y + 2]) / 2, tol, `${note} centre line`);
  };
  /** Union of the elements' rectangles, relative to page 1. */
  const union = selector => h.frame.evaluate(s => {
    const page = document.getElementById('page-0').getBoundingClientRect();
    const rects = [...document.querySelectorAll(s)].map(e => e.getBoundingClientRect());
    return rects.length ? [Math.min(...rects.map(r => r.left)) - page.left, Math.min(...rects.map(r => r.top)) - page.top,
      Math.max(...rects.map(r => r.right)) - page.left, Math.max(...rects.map(r => r.bottom)) - page.top] : null;
  }, selector);
  const aligned = async (state, word, percent, what) => {
    await $('#zoomlbl').fill(String(percent)); await $('#zoomlbl').press('Enter');
    await until(`zoom ${percent}%`, () => h.frame.evaluate(z => Math.abs(S.zoom - z) < 1e-4, percent / 100));
    await tab('annotate'); await pageReady();
    let box = await settledBox();
    const px = (b) => [b[0] * box.width, b[1] * box.height, b[2] * box.width, b[3] * box.height];
    const tol = () => 4 * box.width / state.size[0]; // 4 pt
    const at = state.shown[word];
    await $('#page-0').dblclick({ position: { x: at[0] * box.width, y: at[1] * box.height }, timeout: 10000 });
    await until(`${what}: selection`, () => h.frame.evaluate(() => !!SEL.range));
    assert.equal(await copied(), word, `${what}: the double click selected another word`);
    covers(await union('.selband'), px(state.shown_box[word]), tol(), `${what}: selection bands`);
    await tab('edit'); await pageReady();
    await until('run boxes', () => $('.tspan[title^="Quarterly"]').count());
    box = await settledBox();
    covers(await union('.tspan[title^="Quarterly"]'), px(state.row_box[0]), tol(), `${what}: run overlay`);
    const opened = await openAt(clickWord(state, word));
    assert.ok(!opened.refused, `${what}: the editor did not open: ${JSON.stringify(opened.refused)}`);
    if (opened === 'inplace') { // the line panel is not laid over the page
      box = await settledBox();
      const editor = await union('#editor'), [x0, y0, x1, y1] = px(state.shown_box[word]), [cx, cy] = [(x0 + x1) / 2, (y0 + y1) / 2];
      assert.ok(editor[0] <= cx && cx <= editor[2] && editor[1] <= cy && cy <= editor[3], `${what}: the edit box ${editor.map(Math.round)} is not over the word at ${Math.round(cx)}, ${Math.round(cy)}`);
    }
    await $('#ipcancel, #eclose').first().click();
    await until(`${what}: editor closed`, async () => !(await $('#editor').count()));
    assert.equal(await rev(), state.revision, `${what}: looking changed the document`);
  };
  for (const file of ['rot90', 'rot180', 'rot270', 'crop']) {
    if (!group('ROTATE')) break;
    await run(`ROTATE ${file}: selection and overlays at 75% and 200%, also after an edit and reopening`, async () => {
      const fixture = await openDoc(`${file}.pdf`, `${file}-align.pdf`), [before] = read(fixture.dst);
      let out;
      try {
        for (const percent of [75, 200]) await aligned({ ...before, revision: 0 }, 'revenue', percent, `${file} ${percent}%`);
        await replace(before, 'revenue', 'margins'); // at 200%
        out = await exportTo(`${file}-align-edited.pdf`);
      } finally { await closeDoc(); }
      const [once] = read(out);
      checkEdit(before, once, 'Quarterly margins grew', 'edit at 200%');
      await openDoc(out, `${file}-align-reopened.pdf`);
      try {
        for (const percent of [200, 75]) await aligned({ ...once, revision: 0 }, 'margins', percent, `${file} reopened ${percent}%`);
      } finally { await closeDoc(); }
    });
  }

  // the clips of make_geometry_fixtures.py in source coordinates, y down (the rounded box by its inner chords)
  const down = points => points.map(([x, y]) => [x, 300 - y]);
  const CLIPS = {
    clip_polygon: down([[40, 140], [220, 140], [240, 155], [220, 170], [40, 170], [20, 155]]),
    clip_rounded: down([[48, 140], [212, 140], [220, 148], [220, 162], [212, 170], [48, 170], [40, 162], [40, 148]]),
  };
  const inside = (polygon, [x, y]) => {
    const sides = polygon.map(([ax, ay], i) => { const [bx, by] = polygon[(i + 1) % polygon.length]; return (bx - ax) * (y - ay) - (by - ay) * (x - ax); });
    return sides.every(v => v >= 0) || sides.every(v => v <= 0);
  };
  const stayed = (state, polygon, what) => {
    const words = state.words.filter(w => Math.abs((w[1] + w[3]) / 2 - (row(state)[1] - 4)) < 8);
    assert.ok(words.length >= 3, `${what}: words of the row ${JSON.stringify(state.words)}`);
    for (const w of words) for (const x of [w[0], w[2]]) for (const y of [row(state)[1] - 10.8, row(state)[1] + 3]) {
      assert.ok(inside(polygon, [x, y]), `${what}: "${w[4]}" leaves the clip at ${x}, ${y}`);
    }
  };
  for (const [file, polygon] of Object.entries(CLIPS)) {
    if (!group('CLIP')) break;
    await run(`CLIP ${file}: refuse crossing, accept fitting, undo`, async () => {
      const fixture = await openDoc(`${file}.pdf`), [before] = read(fixture.dst);
      try {
        assert.equal(before.clips.length, 1, `fixture clip: ${JSON.stringify(before.clips)}`);
        // ---- a replacement that would cross the clip ----
        const opened = await openAt(clickWord(before, 'revenue'));
        assert.ok(!opened.refused, `the editor did not open: ${JSON.stringify(opened.refused)}`);
        let refusal = (await typeIn(t => t.replace('grew', 'grew and then a much longer tail'))).refusal;
        if (!refusal?.code) {
          const done = await commit();
          assert.equal(done.kind, 'refused', 'text crossing the clip was accepted');
          refusal = done;
        }
        assert.match(refusal.code, /^text_edit_clip_(polygon|curved|text)$/, `refusal: ${JSON.stringify(refusal)}`);
        assert.equal(await rev(), 0, 'a refused edit changed the revision');
        await $('#ipcancel').click();
        if (await $('#editor-transition-discard').isVisible()) await $('#editor-transition-discard').click();
        await until('editor closed', async () => !(await $('#editor').count()));
        await isOriginal(fixture.original, 'a refused edit changed the document');
        // ---- one that fits ----
        await replace(before, 'revenue', 'margins');
        const [after] = read(await exportTo(`${file}-fits.pdf`));
        checkEdit(before, after, 'Quarterly margins grew', 'fitting edit');
        assert.deepEqual(after.clips, before.clips, 'the clip changed');
        stayed(after, polygon, 'fitting edit');
        // ---- undo ----
        await edited(() => $('#undo').click());
        const undone = await exportTo(`${file}-undone.pdf`);
        await isOriginal(fixture.original, 'undo must restore the original PDF bytes');
        assert.equal(read(undone)[0].raster, before.raster, 'undo must restore the raster');
      } finally { await closeDoc(); }
    });
  }
});
