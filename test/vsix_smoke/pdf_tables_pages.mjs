#!/usr/bin/env node
// P12-2 to P12-4: node test/vsix_smoke/pdf_tables_pages.mjs <candidate.vsix> [--only PAGES,TABLES,FORMS]
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { packagedSmoke, near, norm } from './pdf_packaged_editor.mjs';

const sleep = ms => new Promise(r => setTimeout(r, ms));
const LONGER = 'aaaa bbbb cccc dddd eeee ffff gg aaaa bbbb cccc dddd eeee fff aaaa bbbb cccc dddd eeee fff aaaa bbbb pppp qqqq rrrr ssss tttt uuuu vvvv wwww xxxx yyyy zzzz';
const SHORT = 'aaaa bbbb cccc dddd eeee ffff gg aaaa bbbb';

await packagedSmoke(['PAGES', 'TABLES', 'FORMS'], 'fixtures/make_p11_p13_fixtures.py', 'pdf_reflow_read.py', async h => {
  const { $, group, run, until, openDoc, closeDoc, read, openAt, typeIn, commit, rev, exportTo, edited, point, settle, undoRestores, isOriginal, digest } = h;
  let n = 0;
  const onDoc = (name, file, fn) => run(name, async () => {
    const doc = await openDoc(file, `t${++n}.pdf`);
    try { return await fn(doc, read(doc.dst)); } finally { await closeDoc(); }
  });
  const exported = async () => { const out = await exportTo(`out${++n}.pdf`); return [out, read(out)]; };
  const applied = async () => { const r = await commit(); assert.equal(r.kind, 'accepted', `Apply was refused: ${r.code} ${r.message}`); };
  const discard = async () => {
    await $('#ipcancel').click();
    await sleep(300);
    if (await $('#editor-transition-discard').isVisible()) await $('#editor-transition-discard').click();
    await until('editor closed', async () => !(await $('#editor').count()), 10000);
  };
  /** Open the paragraph at `key`, type `value`, give the consents allowed, Apply. */
  const retype = async (key, value, consents) => {
    assert.equal(await openAt(key), 'inplace');
    await typeIn(() => value);
    assert.equal(await settle(consents), null, 'refused');
    await applied();
  };
  /** Expect the refusal `code` for `value`, with nothing changed and Apply off. */
  const refused = async (key, value, code, consents) => {
    const before = await rev();
    assert.equal(await openAt(key), 'inplace');
    await typeIn(() => value);
    assert.equal(await settle(consents), code);
    assert.ok(await $('#ipsave').isDisabled());
    assert.equal(await rev(), before);
    await discard();
  };
  const row = (d, text) => { const found = d.lines.filter(r => r[2] === text); assert.equal(found.length, 1, `"${text}": ${JSON.stringify(d.lines)}`); return found[0]; };

  // ================================ P12-2: a paragraph continued across pages ================================
  if (group('PAGES')) {
    const fixed = t => /^(head|intro|next one|next two|page \d of \d)$/.test(t);
    const words = (pages, keep) => norm(pages.flatMap(p => [...p.lines].sort((a, b) => a[0] - b[0])).map(r => r[2]).filter(keep).join(' '));
    const carried = p => words([p], t => !fixed(t) && !t.startsWith('mmmm'));
    const own = pages => words(pages, t => t.startsWith('mmmm'));
    const first = () => point(30, 176); // the paragraph's first row on page 1
    const onSecond = d => { const r = d.lines.find(l => !fixed(l[2]) && !l[2].startsWith('mmmm')); assert.ok(r, 'nothing was carried to page 2'); return point(30, r[0] - 4, 1); };
    /** Consent to the continuation: the button names the pages, and each other page shows its own preview. */
    const grow = async () => {
      assert.equal(await openAt(first()), 'inplace');
      await typeIn(() => LONGER);
      assert.equal(await settle({ room: false }), 'paragraph_obstacle');
      assert.equal(await rev(), 0);
      assert.match(await $('#ipnextpage').innerText(), /^Continue across pages (1, )?2, 3$/);
      await $('#ipnextpage').click();
      await until('continuation prepared', () => h.frame.evaluate(() => S.draft?.readyGen === S.draft?.gen && !S.draft.refusal), 30000);
      await until('previews of pages 2 and 3', async () => (await $('#page-1 .ippreview.ipmore').count()) === 1 && (await $('#page-2 .ippreview.ipmore').count()) === 1, 15000);
      await applied();
    };

    await onDoc('PAGES grow over three pages with consent; one undo restores all of them', 'book3.pdf', async (doc, before) => {
      await grow();
      const [, after] = await exported();
      assert.equal(after.length, 3, 'a page was added');
      assert.equal(norm(`${words([after[0]], t => !fixed(t))} ${carried(after[1])}`), LONGER);
      assert.equal(own([after[1], after[2]]), own([before[1]]), "page 2's own paragraph lost or reordered words");
      for (const [i, t] of [[0, 'head'], [0, 'intro'], [0, 'page 1 of 3'], [1, 'head'], [1, 'page 2 of 3'], [2, 'head'], [2, 'page 3 of 3']]) {
        assert.deepEqual(row(after[i], t), row(before[i], t), `${t} moved`);
      }
      assert.ok(row(after[2], 'next one')[0] > row(before[2], 'next one')[0] + 10, 'page 3 did not move down');
      assert.ok(after.every(p => p.lines.filter(r => !/^page /.test(r[2])).every(r => r[0] <= 232.1)), 'text reaches the footer');
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
    await onDoc('PAGES reopen, edit from the second page, shrink back, undo one step', 'book3.pdf', async (doc, before) => {
      await grow();
      const [out, grown] = await exported();
      await openDoc(out, `t${++n}.pdf`);
      assert.equal(await openAt(onSecond(grown[1])), 'inplace');
      assert.equal(norm(await h.frame.evaluate(() => S.draft.original)), LONGER, 'the two parts are not one paragraph');
      await typeIn(() => `${LONGER} kkkk`);
      assert.equal(await settle({ room: false, next: true }), null);
      await applied();
      const [, edited2] = await exported(), longer = await digest();
      assert.equal(norm(`${words([edited2[0]], t => !fixed(t))} ${carried(edited2[1])}`), `${LONGER} kkkk`);
      await retype(onSecond(edited2[1]), SHORT, { room: true, next: true });
      const [, shrunk] = await exported();
      assert.equal(words([shrunk[0]], t => !fixed(t)), SHORT);
      assert.equal(carried(shrunk[1]), '', 'rows stayed on page 2');
      assert.equal(own([shrunk[1], shrunk[2]]), own([before[1]]));
      near(shrunk[1].lines.filter(r => r[2].startsWith('mmmm')).reduce((m, r) => Math.min(m, r[0]), 999), 50, 0.5, "page 2's text moved back up");
      await undoRestores(longer);
    });
    await onDoc('PAGES a linked paragraph keeps its width', 'book3.pdf', async () => {
      await grow();
      const [out] = await exported();
      await openDoc(out, `t${++n}.pdf`);
      assert.equal(await openAt(first()), 'inplace');
      await until('first preview', () => h.frame.evaluate(() => S.draft?.token && S.draft.readyGen === S.draft.gen));
      await $('#editor .ipsize').press('Shift+ArrowLeft');
      assert.match(String(await settle({ room: false })), /^(next_page_format|paragraph_width)_unsupported$/);
      assert.ok(await $('#ipsave').isDisabled());
      assert.equal(await rev(), 0);
      await discard();
    });
    await onDoc('PAGES a tagged page is continued too (its tags: pdf_tags_redact.mjs)', 'book_tagged.pdf', async (doc, before) => {
      await retype(first(), LONGER, { room: false, next: true });
      const [, after] = await exported();
      assert.equal(norm(`${words([after[0]], t => !fixed(t))} ${carried(after[1])}`), LONGER);
      assert.ok(row(after[1], 'next one')[0] > row(before[1], 'next one')[0] + 10, 'page 2 did not move down');
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
  }

  // ================================ P12-3: table cells ================================
  if (group('TABLES')) {
    const cell = (x, baseline) => point(x, 300 - baseline - 4);
    const horizontals = d => d.graphics.map(g => g[1]).filter(r => r[3] - r[1] < 1).map(r => r[1]).sort((a, b) => a - b);
    const word = (d, w) => { const found = d.words.filter(v => v[4] === w); assert.equal(found.length, 1, `word ${w}: ${JSON.stringify(d.words.map(v => v[4]))}`); return found[0]; };
    /** `text`'s row moved down by `dy` and kept its x. */
    const movedBy = (before, after, text, dy) => { near(row(after, text)[0] - row(before, text)[0], dy, 0.3, `${text} baseline`); near(row(after, text)[1], row(before, text)[1], 0.1, `${text} x`); };

    await onDoc('TABLES a merged header grows; rules and its link follow; shorter text keeps the height; undo', 'cells_header.pdf', async (doc, [before]) => {
      const value = 'head aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj kkkk llll mmmm';
      await retype(cell(30, 130), value);
      const [out, [after]] = await exported();
      const dy = row(after, 'low')[0] - row(before, 'low')[0];
      assert.ok(dy > 5, `the row below moved ${dy}`);
      movedBy(before, after, 'right', dy);
      assert.deepEqual(row(after, 'page 1'), row(before, 'page 1'));
      near(word(after, 'head')[1], word(before, 'head')[1], 0.3, 'the header moved');
      assert.ok(horizontals(after).some(y => Math.abs(y - (190 + dy)) < 0.6), `the rule under the header did not move: ${horizontals(after)}`);
      assert.ok(after.words.filter(w => w[1] < 190 + dy).every(w => w[0] >= 20 && w[2] <= 220), 'text leaves the cell');
      assert.equal(after.links.length, 1);
      near(after.links[0][0][1], before.links[0][0][1], 0.3, 'link top');
      near(after.links[0][0][3], before.links[0][0][3] + dy, 0.6, 'the link covers the grown cell');
      await openDoc(out, `t${++n}.pdf`);
      await retype(cell(30, 130), 'head');
      const [, [shorter]] = await exported();
      assert.deepEqual(row(shorter, 'low'), row(after, 'low'), 'a shorter cell changed the row height');
      await undoRestores(out, `undo${++n}.pdf`);
    });
    await onDoc('TABLES the cell beside a row-spanning cell grows; the spanning cell stays', 'cells_rows.pdf', async (doc, [before]) => {
      await retype(cell(130, 130), 'top aaaa bbbb cccc dddd eeee ffff');
      const [, [after]] = await exported();
      const dy = row(after, 'low')[0] - row(before, 'low')[0];
      assert.ok(dy > 5);
      assert.deepEqual(row(after, 'side'), row(before, 'side'), 'the spanning cell text moved');
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
    for (const [name, x, baseline, old, value, keep] of [
      ['right-aligned', 91, 160, '7', '9876', w => w[2]],
      ['centred', 137, 200, 'ab', 'abcd', w => (w[0] + w[2]) / 2],
      ['decimal', 228, 200, '12.5', '312.5', w => w[2]],
    ]) {
      await onDoc(`TABLES a ${name} number keeps its alignment`, 'cells_align.pdf', async (doc, [before]) => {
        await retype(cell(x, baseline), value);
        const [, [after]] = await exported();
        near(keep(word(after, value)), keep(word(before, old)), 1, `${name} anchor`);
        assert.ok(Math.abs(word(after, value)[0] - word(before, old)[0]) > 3, 'the text did not grow leftwards');
        assert.deepEqual(after.words.filter(w => w[4] !== value).map(w => w.slice(0, 5)), before.words.filter(w => w[4] !== old).map(w => w.slice(0, 5)), 'another cell changed');
        await undoRestores(doc.original, `undo${++n}.pdf`);
      });
    }
    await onDoc('TABLES another number of decimals is refused in a decimal column', 'cells_align.pdf', async () => {
      await refused(cell(228, 200), '12.75', 'table_alignment_unsupported');
    });
    await onDoc('TABLES a tagged cell grows and the table /BBox grows with it', 'cells_tagged.pdf', async (doc, [before]) => {
      assert.deepEqual(before.tag_boxes, [[20, 110, 220, 150]]);
      await retype(cell(30, 130), 'one aaaa bbbb cccc dddd eeee ffff');
      const [, [after]] = await exported();
      const [[x0, y0, x1, y1]] = after.tag_boxes;
      assert.deepEqual([x0, x1, y1], [20, 220, 150]);
      assert.ok(y0 < 105, `the /BBox bottom stayed at ${y0}`);
      assert.ok(horizontals(after).some(y => Math.abs(y - (300 - y0)) < 0.6), 'the /BBox does not end on the moved rule');
      row(after, 'two');
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
    await onDoc('TABLES tags that disagree with the grid refuse growth', 'cells_disagree.pdf', async () => {
      await refused(cell(30, 130), 'one aaaa bbbb cccc dddd eeee ffff', 'table_tags_disagree');
    });
  }

  // ================================ P12-4: room inside forms ================================
  if (group('FORMS')) {
    const WORDS = 'aaaa bbbb cccc dddd eeee ffff gggg hhhh aaaa bbbb cccc dddd eeee ffff gggg hhhh';
    const para = () => point(40, 66); // first row at baseline 70 from the top
    const side = (d, right) => d.words.filter(w => (w[0] >= 200) === right).map(w => w.slice(0, 5));
    const below = (d, right) => { const w = side(d, right).find(v => v[4] === 'below'); assert.ok(w); return w[1]; };
    const text = (d, right) => side(d, right).map(w => w[4]).join(' ');

    for (const file of ['form_shared.pdf', 'form_nested.pdf']) {
      await onDoc(`FORMS ${file}: room is made inside the copy; reopen, edit again, undo`, file, async (doc, [before]) => {
        await retype(para(), WORDS);
        const [out, [after]] = await exported();
        assert.equal(text(after, false), `${WORDS} below stays`);
        assert.ok(below(after, false) > below(before, false) + 5, 'the content below did not move');
        assert.deepEqual(side(after, true), side(before, true), 'the other instance of the form changed');
        await openDoc(out, `t${++n}.pdf`);
        await retype(para(), 'aaaa bbbb cccc dddd');
        const [, [again]] = await exported();
        assert.equal(text(again, false), 'aaaa bbbb cccc dddd below stays');
        await undoRestores(out, `undo${++n}.pdf`);
      });
    }
    for (const [file, value] of [['form_shared.pdf', Array(12).fill('aaaa bbbb cccc dddd').join(' ')], ['form_clip.pdf', WORDS]]) {
      await onDoc(`FORMS ${file}: room past the form box or host clip is refused as form_bounds`, file, async doc => {
        await h.frame.evaluate(() => {
          window.__why = []; const orig = api;
          api = async function (...args) { try { return await orig.apply(this, args); } catch (e) { window.__why.push(e?.body?.details); throw e; } };
        });
        assert.equal(await openAt(para()), 'inplace');
        await typeIn(() => value);
        const code = await settle();
        const why = await h.frame.evaluate(() => window.__why.at(-1));
        assert.ok(code === 'form_bounds' || why?.below_blocked?.reason === 'form_bounds', `${code} ${JSON.stringify(why)}`);
        assert.ok(await $('#ipsave').isDisabled());
        assert.ok(!(await $('#ipmovebelow').isVisible()));
        assert.equal(await rev(), 0);
        await discard();
        await isOriginal(doc.original, 'a refusal changed the document');
      });
    }
  }
});
