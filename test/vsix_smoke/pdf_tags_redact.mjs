#!/usr/bin/env node
// P13-3 and P14-1: node test/vsix_smoke/pdf_tags_redact.mjs <candidate.vsix> [--only TAGS,REDACT]
import assert from 'node:assert/strict';
import { packagedSmoke } from './pdf_packaged_editor.mjs';

// the texts of pdf_tables_pages.mjs PAGES
const LONGER = 'aaaa bbbb cccc dddd eeee ffff gg aaaa bbbb cccc dddd eeee fff aaaa bbbb cccc dddd eeee fff aaaa bbbb pppp qqqq rrrr ssss tttt uuuu vvvv wwww xxxx yyyy zzzz';
const SHORT = 'aaaa bbbb cccc dddd eeee ffff gg aaaa bbbb';
// owned text is compared without spaces: a row break leaves none in the content strings
const bare = s => s.replace(/\s+/g, '');

await packagedSmoke(['TAGS', 'REDACT'], 'fixtures/make_p11_p13_fixtures.py', 'pdf_tags_read.py', async h => {
  const { $, group, run, until, openDoc, closeDoc, read, openAt, typeIn, commit, rev, exportTo, edited, clickTool, selectWord, settle, undoRestores, tab, point, digest } = h;
  let n = 0;
  const onDoc = (name, fn, file = 'tagged.pdf') => run(name, async () => {
    const doc = await openDoc(file, `g${++n}.pdf`);
    try { return await fn(doc, read(doc.dst)[0]); } finally { await closeDoc(); }
  });
  const exported = async () => read(await exportTo(`tags${++n}.pdf`))[0];
  const key = k => $(`#reading-panel [data-key="${k}"]`);
  const reading = async () => { await $('#sidebar-tab-reading').click(); await until('reading order', () => $('#reading-panel [role="treeitem"]').count(), 15000); };
  const owned = (d, role) => d.tags.filter(t => t[0] === role).map(t => t[1]);
  const retype = async (value, key = 'aaaa', consents) => {
    assert.equal(await openAt(key), 'inplace');
    await typeIn(() => value);
    assert.equal(await settle(consents), null, 'refused');
    assert.equal((await commit()).kind, 'accepted');
  };
  const onward = { room: false, next: true };
  const first = () => point(30, 176); // the first row of the paragraph at the foot of page 1
  /** The elements other than those holding `texts`, and, in order, those: one element for each text. */
  const split = (d, ...texts) => {
    const held = texts.map(t => {
      const found = d.owned.filter(e => bare(e.text) === bare(t));
      assert.equal(found.length, 1, `one element owning "${t}": ${JSON.stringify(d.owned)}`);
      return found[0];
    });
    return [d.owned.filter(e => !held.includes(e)), ...held];
  };

  if (group('TAGS')) {
    await onDoc('TAGS an edited paragraph stays under its element, twice, and undo restores the file', async (doc, before) => {
      assert.ok(owned(before, 'P').includes('aaaa bbbb cccc dddd'));
      await retype('aaaa bbbb cccc eeee');
      await retype('aaaa bbbb ffff');
      const after = await exported();
      assert.ok(owned(after, 'P').includes('aaaa bbbb ffff'), JSON.stringify(after.tags));
      assert.equal(after.tags.length, before.tags.length);
      await edited(() => $('#undo').click());
      await undoRestores(doc.original, `u${n}.pdf`);
    });
    await onDoc('TAGS a paragraph carried to the next page stays one element, and comes back when shrunk', async (doc, before) => {
      // owned[0] is Document, [1] the intro, [2] the paragraph that grows
      const foot = before.owned[2].text;
      assert.ok(before.consistent && LONGER.startsWith(bare(foot).slice(0, 4)), JSON.stringify(before.owned));
      const same = (d, text, pages) => {
        const [rest, grown] = split(d, text);
        assert.deepEqual([grown.role, grown.pages], ['P', pages]);
        assert.deepEqual(rest, split(before, foot)[0], 'another element changed');
        assert.equal(d.owned.length, before.owned.length, 'the element count changed');
        assert.ok(d.consistent, 'page marks, elements and the ParentTree disagree');
      };
      await retype(LONGER, first(), onward);
      const out = await exportTo(`tags${++n}.pdf`), grown = read(out)[0];
      same(grown, LONGER, [0, 1]);
      const carried = grown.lines[1].find(([, t]) => t && LONGER.includes(t));
      assert.ok(carried, `nothing was carried to page 2: ${JSON.stringify(grown.lines[1])}`);
      await openDoc(out, `t${++n}.pdf`);
      const longer = await digest();
      await retype(SHORT, point(30, carried[0] - 4, 1), { room: true, next: true });
      same(await exported(), SHORT, [0]);
      await undoRestores(longer);
    }, 'tagged_book.pdf');
    await onDoc('TAGS a full next page passes its own paragraph on under its own element', async (doc, before) => {
      // owned[0] is Document, then the intro, page 1's foot, page 2's paragraph, page 3's
      const foot = before.owned[2].text, full = before.owned[3].text;
      assert.ok(before.consistent && full.startsWith('mmmm'), JSON.stringify(before.owned));
      await retype(LONGER, first(), onward);
      const after = await exported();
      const [rest, grown, passed] = split(after, LONGER, full);
      assert.deepEqual([grown.role, grown.pages, passed.role, passed.pages], ['P', [0, 1], 'P', [1, 2]]);
      assert.deepEqual(rest, split(before, foot, full)[0], 'another element changed');
      assert.equal(after.owned.length, before.owned.length, 'the element count changed');
      assert.ok(after.consistent, 'page marks, elements and the ParentTree disagree');
      await undoRestores(doc.original, `u${n}.pdf`);
    }, 'tagged_book_full.pdf');
    await onDoc('TAGS a loose line becomes a heading from the Reading order panel, then decoration after asking', async () => {
      await tab('annotate'); await selectWord(30, 146); // in Edit a double click opens the editor
      await reading(); await key('kind').selectOption('H2');
      await edited(() => key('tag').click());
      assert.deepEqual(owned(await exported(), 'H2'), ['loose']);
      await selectWord(30, 146);
      const at = await rev();
      await key('deco').click();
      await until('the panel asks first', () => key('yes').count(), 15000);
      assert.equal(await rev(), at);
      await edited(() => key('yes').click());
      assert.deepEqual(owned(await exported(), 'H2').filter(Boolean), []);
    });
    await onDoc('TAGS the accessibility check lists the untagged line', async () => {
      await reading(); await key('check').click();
      await until('findings', () => $('#reading-panel [aria-label="Accessibility problems"]').count(), 20000);
      assert.match(await $('#reading-panel [aria-label="Accessibility problems"]').innerText(), /tag/i);
    });
  }

  if (group('REDACT')) {
    await onDoc('REDACT a word leaves no copy in tags, notes, records or private data; the rest stays tagged', async (doc, before) => {
      assert.ok(before.held.length >= 5, 'the fixture lost its copies');
      await tab('edit'); await selectWord(30, 96);
      await edited(() => clickTool('#redact-tool'));
      const after = await exported();
      assert.deepEqual(after.held, []);
      assert.equal(after.raw, false, 'the word is still in the raw file');
      assert.ok(after.structure && /kept/.test(after.text) && /aaaa bbbb cccc dddd/.test(after.text));
      assert.deepEqual(after.notes, []); assert.equal(after.links, before.links);
      assert.ok(owned(after, 'Link').includes('site'), JSON.stringify(after.tags));
      await undoRestores(doc.original, `u${n}.pdf`);
    }, 'tagged_record.pdf');
    await onDoc('REDACT after editing the paragraph first: its earlier wording is gone too', async () => {
      assert.equal(await openAt('Zebrafish'), 'inplace');
      await typeIn(() => 'Zebrafish kept again');
      assert.equal(await settle(), null, 'refused');
      assert.equal((await commit()).kind, 'accepted');
      await selectWord(30, 96);
      await edited(() => clickTool('#redact-tool'));
      const after = await exported();
      assert.deepEqual(after.held, []); assert.equal(after.raw, false);
      assert.match(after.text, /kept again/);
    });
    await onDoc('REDACT a word over a picture leaves render, text and picture pixels; what is beside it stays', async (doc, before) => {
      // the 400x300 page renders one pixel per point; the picture's pixel (x, y) lies at page (x + 20, y + 80)
      const region = (hex, width, x0, x1, y0, y1) => {
        const rows = [];
        for (let y = y0; y < y1; y++) rows.push(hex.slice((y * width + x0) * 6, (y * width + x1) * 6));
        return rows.join('');
      };
      const page = (d, ...box) => region(d.render, 400, ...box), picture = (d, ...box) => region(d.image, 160, ...box);
      const black = (hex, what) => assert.ok(Buffer.from(hex, 'hex').every(v => v < 16), `${what} is not blacked out`);
      assert.deepEqual(before.image_size, [160, 40, 3], 'fixture picture');
      assert.match(before.text, /Zebrafish kept/);
      await tab('edit'); await selectWord(30, 100);
      await edited(() => clickTool('#redact-tool'));
      const after = await exported();
      assert.ok(!after.text.includes('Zebrafish'), `the word is still extracted: ${after.text}`);
      for (const rest of ['kept', 'above stays', 'below stays']) assert.ok(after.text.includes(rest), `"${rest}" is gone: ${after.text}`);
      assert.equal(after.raw, false, 'the word is still in the raw file');
      // the middle band of the word (the covering box is trimmed to the letters' middle), on the page and inside the picture
      black(page(after, 22, 72, 99, 101), 'the rendered word');
      assert.deepEqual(after.image_size, before.image_size, 'the picture changed size');
      black(picture(after, 2, 52, 19, 21), 'the picture under the word');
      // to the right of the word (with "kept" on it), and the two other lines
      for (const [box, what] of [[[78, 180, 80, 120], 'the picture beside the word'], [[0, 400, 35, 65], 'the line above'], [[0, 400, 125, 150], 'the line below']]) {
        assert.ok(page(after, ...box) === page(before, ...box), `${what} changed in the render`);
      }
      assert.ok(picture(after, 58, 160, 0, 40) === picture(before, 58, 160, 0, 40), 'picture pixels beside the word changed');
      await undoRestores(doc.original, `u${n}.pdf`);
    }, 'scan.pdf');
  }
});
