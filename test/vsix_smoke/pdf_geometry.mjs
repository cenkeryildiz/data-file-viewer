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
  const { $, group, run, until, openDoc, closeDoc, pageReady, read, openAt, typeIn, commit, tryEdit, assertEdited, rev, exportTo, edited, isOriginal } = h;
  /** Click the page at the point where `word` is displayed (rotation and crop applied), not a chosen overlay element. */
  const clickWord = (state, word) => async () => {
    await pageReady();
    const at = state.shown[word];
    assert.ok(at, `${word} is not on the page`);
    const box = await $('#page-0').boundingBox();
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
        if (refusal?.code === 'growth_needs_permission') {
          await $('#ipgrowbox').check();
          refusal = await until('answer with growth allowed', () => h.frame.evaluate(() => {
            const d = S.draft;
            return d && !d.pending && d.answered === d.gen && d.refusal?.code !== 'growth_needs_permission'
              && (d.refusal ? { code: d.refusal.code } : d.token && d.readyGen === d.gen && { code: null });
          }));
        }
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
