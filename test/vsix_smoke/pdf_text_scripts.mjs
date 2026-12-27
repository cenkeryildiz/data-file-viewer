#!/usr/bin/env node
// P11-1 to P11-3: node test/vsix_smoke/pdf_text_scripts.mjs <candidate.vsix> [--only FONTS,SCRIPTS,BREAKS]
// SCRIPTS needs Arial, Tahoma and Devanagari Sangam MN (macOS Supplemental fonts); a missing face FAILS its checks by name.
import assert from 'node:assert/strict';
import { readFileSync, existsSync } from 'node:fs';
import path from 'node:path';
import { packagedSmoke, near } from './pdf_packaged_editor.mjs';

const sleep = ms => new Promise(r => setTimeout(r, ms));
const HE = 'שלום עולם', HE_LONGER = 'שלום עולם עב', AR = 'مرحبا world 2026', TH = 'สวัสดีครับ', DEVA = 'किताब नमस्ते';

await packagedSmoke(['FONTS', 'SCRIPTS', 'BREAKS'], 'fixtures/make_p11_p13_fixtures.py', 'pdf_reflow_read.py', async h => {
  const { $, group, run, until, openDoc, closeDoc, tab, pageReady, clickTool, read, openAt, typeIn, commit, tryEdit, assertEdited,
    rev, exportTo, point, settle, linePanel, undoRestores, isOriginal, copied, find, closeFind, at, drag } = h;
  const info = () => JSON.parse(readFileSync(path.join(h.fx, 'glyphs.json'), 'utf8'));
  /** `name` on a fresh copy of fixture `file`; the copy and the fixture must be unchanged afterwards. */
  let n = 0;
  const onDoc = (name, file, fn) => run(name, async () => {
    if (!file.startsWith('/') && !existsSync(path.join(h.fx, file))) throw new Error(`FACE MISSING, not tested: ${info().missing[file]}`);
    const doc = await openDoc(file, `t${++n}.pdf`);
    try { return await fn(doc, read(doc.dst)); } finally { await closeDoc(); }
  });
  const exported = async () => { const out = await exportTo(`out${++n}.pdf`); return [out, read(out)[0]]; };
  const discard = async () => {
    await $('#eclose, #ipcancel').first().click();
    await sleep(300);
    if (await $('#editor-transition-discard').isVisible()) await $('#editor-transition-discard').click();
    await until('editor closed', async () => !(await $('#editor').count()), 10000);
  };
  /** Rows of the page as [baseline, x0, x1, text], top to bottom. */
  const rows = d => d.ends.filter(r => !r[3].startsWith('page ')).sort((a, b) => a[0] - b[0]);
  const faceName = s => s.replace(/^[A-Z]{6}\+/, '');
  const ids = d => d.glyphs.map(g => g.glyph).sort((a, b) => a - b);

  // ================================ P11-1: encodings and subsets ================================
  if (group('FONTS')) {
    const P = () => point(30, 46);
    await onDoc('FONTS new glyphs in an Identity-H TrueType subset, then again after reopening', 'cid_subset.pdf', async (doc, [before]) => {
      assertEdited(await tryEdit(P(), t => t.replace('Hello', 'Hello ş€')), 'the insertion');
      const [out, once] = await exported();
      assert.deepEqual(rows(once).map(r => r[3]), ['Hello ş€ world', 'and more words follow here']);
      assert.deepEqual(rows(once)[1], rows(before)[1], 'the other row moved');
      const was = before.glyphs.find(g => g.char === 'H'), is = once.glyphs.find(g => g.char === 'H');
      assert.equal(is.glyph, was.glyph, 'an untouched glyph was renumbered');
      assert.equal(faceName(is.font), faceName(was.font));
      for (const c of ['ş', '€']) {
        const found = once.glyphs.filter(g => g.char === c);
        assert.equal(found.length, 1, `${c} drawn once`);
        assert.equal(faceName(found[0].font), faceName(was.font), `${c} came from another face`);
        assert.ok(once.fonts.some(([name, embedded]) => embedded && faceName(name) === faceName(found[0].font)));
      }
      await undoRestores(doc.original, `undo${++n}.pdf`);
      await openDoc(out, `t${++n}.pdf`);
      assertEdited(await tryEdit(P(), t => t.replace('world', 'world ğ')), 'the second insertion');
      const [, twice] = await exported();
      assert.deepEqual(rows(twice).map(r => r[3]), ['Hello ş€ world ğ', 'and more words follow here']);
      await undoRestores(out, `undo${++n}.pdf`);
    });
    // usecmap.pdf is left out: the pinned reader extracts no text through /UseCMap, so its line cannot be clicked
    for (const [file, first, second] of [['mixed.pdf', ['café mör and tea', 'tea and mör café'], 'mör tea and café']]) {
      await onDoc(`FONTS ${file}: reorder words through its CMap, reopen, again`, file, async (doc, [before]) => {
        assertEdited(await tryEdit(P(), t => t.replace(first[0], first[1])), 'the edit');
        const [out, once] = await exported();
        assert.equal(rows(once)[0][3], first[1]);
        assert.deepEqual(ids(once), ids(before), 'other glyphs are drawn: the codes were derived wrongly');
        await undoRestores(doc.original, `undo${++n}.pdf`);
        await openDoc(out, `t${++n}.pdf`);
        assertEdited(await tryEdit(P(), t => t.replace(first[1], second)), 'the second edit');
        const [, twice] = await exported();
        assert.equal(rows(twice)[0][3], second);
        assert.deepEqual(ids(twice), ids(before));
      });
    }
    await onDoc('FONTS a letter the embedded CMap lacks is never written silently', 'mixed.pdf', async () => {
      assert.equal(await openAt(P()), 'inplace');
      await typeIn(t => t.replace('tea', 'tez'));
      const code = await settle({ room: false });
      if (code === null) assert.ok(await $('#ipfallback').isVisible(), 'accepted a new glyph without offering another face');
      else assert.ok(['missing_glyph', 'source_cmap_mixed_codespace', 'fallback_unavailable'].includes(code), code);
      assert.ok(await $('#ipsave').isDisabled());
      assert.equal(await rev(), 0);
      await discard();
      return code ?? 'fallback offered';
    });
    await onDoc('FONTS a predefined CMap stays refused by name', 'predefined.pdf', async () => {
      await tab('edit'); await pageReady(); // the reader cannot decode it, so there is no run to click
      await point(30, 46)(); await sleep(1500);
      assert.equal(await $('#editor').count(), 0, 'an editor opened');
      assert.equal(await rev(), 0);
    });
  }

  // ================================ P11-2: shaped scripts ================================
  // fixtures: 'plain words here' at baseline 80 from the top (x 20) with a box under it, 'stays untouched' below
  const LINE = () => point(30, 76);
  const onRow = d => d.glyphs.filter(g => Math.abs(g.y - 80) < 8).sort((a, b) => a.x - b.x);
  const others = d => d.ends.filter(r => Math.abs(r[0] - 80) >= 8);
  const addText = async (x, y, value) => {
    await tab('edit'); await pageReady();
    await clickTool('#native-text-tools > button');
    await until('Add text armed', async () => (await $('#native-text-tools > button').getAttribute('aria-pressed')) === 'true');
    await h.page.mouse.click(...await at(x, y));
    await until('insert form', () => h.frame.evaluate(() => !document.querySelector('#native-text-tools span').hidden));
    const shown = async loc => { for (let i = 0; i < 4 && !(await loc.isVisible()); i++) { await $('#tools-more').click(); await sleep(300); } };
    const apply = $('#native-text-tools').getByRole('button', { name: 'Apply', exact: true });
    await shown($('#native-text-tools textarea')); await $('#native-text-tools textarea').fill(value);
    const before = await rev(), errs = await h.frame.evaluate(() => window.__errs.length);
    await sleep(500); await shown(apply); await apply.click();
    // object_unsupported only says that the click met no object to select
    const refused = () => h.frame.evaluate(e => window.__errs.slice(e).find(x => x.code !== 'object_unsupported')?.code ?? null, errs);
    await until('text added or refused', async () => (await rev()) > before || await refused(), 30000);
    return (await rev()) > before ? null : refused();
  };
  if (group('SCRIPTS')) {
    const glyph = (key, c) => info().glyphs[key][c];
    const cases = [
      ['Hebrew', 'he.pdf', HE, g => assert.deepEqual(g.map(x => x.glyph), [...HE].reverse().filter(c => c !== ' ').map(c => glyph('he', c)), 'glyphs are not in visual (right to left) order')],
      ['Arabic with Latin and numbers', 'he.pdf', AR, g => {
        const x = c => g.find(v => v.glyph === glyph('he', c))?.x;
        assert.ok(x('w') !== undefined && x('w') < x('d'), 'the Latin word does not read left to right');
        assert.notDeepEqual(g.slice(-5).map(v => v.glyph), [...'مرحبا'].reverse().map(c => glyph('ar', c)), 'Arabic letters were not joined');
      }],
      ['Thai', 'th.pdf', TH, g => assert.equal(g[0].glyph, glyph('th', 'ส'))],
      ['Devanagari', 'deva.pdf', DEVA, g => assert.notEqual(g[0].glyph, glyph('deva', 'क'), 'the vowel sign drawn before its consonant was not reordered')],
    ];
    for (const [script, file, value, shaped] of cases) {
      await onDoc(`SCRIPTS ${script}: replace a line, read it back, find it, undo`, file, async (doc, [before]) => {
        await linePanel(LINE());
        await typeIn(() => value);
        const done = await commit();
        assert.equal(done.kind, 'accepted', `refused: ${done.code} ${done.message}`);
        const [, after] = await exported();
        assert.deepEqual(after.actual, [value], '/ActualText is not the typed text in logical order');
        assert.deepEqual(others(after), others(before), 'another line changed');
        const g = onRow(after);
        near(g[0].x, 20, 3, 'the line kept its left edge');
        shaped(g);
        const found = await find(value);
        assert.equal(found.position, '1 of 1 matches', found.status);
        assert.ok(found.quads.length >= 1);
        for (const q of found.quads) assert.ok(q[0] > 17 && q[2] < g.at(-1).x + 16 && q[1] < 80 && q[3] > 72, `highlight off the line: ${q}`);
        await closeFind();
        await undoRestores(doc.original, `undo${++n}.pdf`);
      });
      await onDoc(`SCRIPTS ${script}: insert text with Add text, undo`, file, async (doc, [before]) => {
        assert.equal(await addText(20, 150, value), null, 'refused');
        const [, after] = await exported();
        assert.deepEqual(after.actual, [value]);
        assert.deepEqual(others(after).filter(r => Math.abs(r[0] - 200) < 1), others(before).filter(r => Math.abs(r[0] - 200) < 1), 'the other line changed');
        assert.ok(after.glyphs.some(g => g.y > 140 && g.y < 175), 'nothing drawn where it was clicked');
        await undoRestores(doc.original, `undo${++n}.pdf`);
      });
    }
    await onDoc('SCRIPTS a shaped line is edited again after reopening and keeps its right edge', 'he.pdf', async () => {
      await linePanel(LINE());
      await typeIn(() => HE);
      assert.equal((await commit()).kind, 'accepted');
      const [out, once] = await exported();
      await openDoc(out, `t${++n}.pdf`);
      assertEdited(await tryEdit(LINE(), () => HE_LONGER), 'the second edit of the shaped line');
      const [, twice] = await exported();
      assert.deepEqual(twice.actual, [HE_LONGER]);
      near(onRow(twice).at(-1).x, onRow(once).at(-1).x, 3, 'the rightmost glyph moved');
      assert.ok(onRow(twice)[0].x < onRow(once)[0].x, 'the longer line did not grow to the left');
      await undoRestores(out, `undo${++n}.pdf`);
    });
    await onDoc('SCRIPTS refusals: an unshaped script and a direction control', 'he.pdf', async doc => {
      await linePanel(LINE());
      for (const [value, code] of [['বাংলা', 'text_shaping_script_unsupported'], [`${HE}\u200f`, 'text_shaping_bidi_mixed']]) {
        await typeIn(() => value);
        const done = await commit();
        assert.equal(done.kind, 'refused', `${code}: accepted`);
        assert.equal(done.code, code, done.message);
        assert.equal(await rev(), 0);
      }
      await discard();
      await isOriginal(doc.original, 'a refusal changed the document');
    });
  }

  // ================================ P11-3: line breaks ================================
  // breaks.pdf: a column of 19 characters (x 20 to 134); two rows, so the column is fixed
  if (group('BREAKS')) {
    const plain = s => s.replace(/\u00a0/g, ' ');
    const text = d => rows(d).map(r => plain(r[3]));
    const retype = async (value, key = point(30, 46)) => {
      assert.equal(await openAt(key), 'inplace');
      await typeIn(() => value);
      assert.equal(await settle(), null, 'refused');
      assert.equal((await commit()).kind, 'accepted');
      return exported();
    };
    const inColumn = (d, right) => { for (const r of rows(d)) assert.ok(r[2] <= right + 1, `row "${r[3]}" ends at ${r[2]}, past ${right}`); };

    await onDoc('BREAKS a compound parts at its own hyphens', 'breaks.pdf', async doc => {
      const value = 'aaaa bbbb credit-counterparty-exposure cccc';
      const [, after] = await retype(value);
      inColumn(after, 134);
      const got = text(after);
      assert.ok(got.some(r => r.endsWith('-')), `no break at a hyphen: ${JSON.stringify(got)}`);
      assert.equal(got.reduce((a, r) => a + (a.endsWith('-') ? '' : a && ' ') + r, ''), value, 'a hyphen was added or lost');
      await undoRestores(doc.original, `undo${++n}.pdf`);
    });
    await onDoc('BREAKS a soft hyphen is drawn at the break and absent from search and copy', 'breaks.pdf', async () => {
      const [out, after] = await retype('aaaa bbbb Versicherungs\u00adgesellschaft cccc');
      inColumn(after, 134);
      const got = text(after), i = got.findIndex(r => /Versicherungs[-\u00ad\u2010]$/.test(r));
      assert.ok(i >= 0 && got[i + 1].startsWith('gesellschaft'), JSON.stringify(got));
      await openDoc(out, `t${++n}.pdf`);
      const found = await find('Versicherungsgesellschaft');
      assert.equal(found.position, '1 of 1 matches', found.status);
      assert.equal(found.quads.length, 2, 'one highlight per row');
      await closeFind();
      await tab('annotate'); await pageReady();
      const last = rows(after).at(-1);
      await drag(await at(21, rows(after)[0][0] - 4), await at(last[2] + 1, last[0] - 4));
      await until('the whole selection is copied without the soft hyphen', async () => plain(await copied()) === 'aaaa bbbb Versicherungsgesellschaft cccc', 10000);
    });
    await onDoc('BREAKS a no-break space keeps its words on one row, an ordinary space does not', 'breaks.pdf', async doc => {
      const [, tied] = await retype('aaaa bbbb cccc 125\u00a0%');
      assert.deepEqual(text(tied), ['aaaa bbbb cccc', '125 %']);
      await undoRestores(doc.original, `undo${++n}.pdf`);
      const [, loose] = await retype('aaaa bbbb cccc 125 %');
      assert.deepEqual(text(loose), ['aaaa bbbb cccc 125', '%']);
    });
    for (const [key, value] of [['ja', 'あいうえおかきくけこ。さしすせそたちつあいうえおか'],
      ['zh', '天地玄黄宇宙洪荒日月。盈昃辰宿列张寒来天地玄黄宇宙']]) {
      await onDoc(`BREAKS ${key}: rows part between characters, never before a full stop`, `cjk_${key}.pdf`, async (doc, [before]) => {
        const [, after] = await retype(value);
        inColumn(after, before.ends.reduce((m, r) => Math.max(m, r[2]), 0));
        const got = rows(after).map(r => r[3]);
        assert.ok(got.length >= 3, JSON.stringify(got));
        assert.equal(got.join(''), value, 'characters or spaces changed');
        assert.ok(got.every(r => !/^[。、]/.test(r)), `a row begins with punctuation: ${JSON.stringify(got)}`);
        await undoRestores(doc.original, `undo${++n}.pdf`);
      });
    }
    await onDoc('BREAKS a word with no legitimate break is refused by name', 'breaks.pdf', async () => {
      assert.equal(await openAt(point(30, 46)), 'inplace');
      await typeIn(() => `aaaa ${'b'.repeat(40)} cccc`);
      assert.match(await settle(), /^paragraph_(word_overrun|layout_unsupported)$/);
      assert.ok(await $('#ipsave').isDisabled());
      assert.equal(await rev(), 0);
      await discard();
    });
  }
});
