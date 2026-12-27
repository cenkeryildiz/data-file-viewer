#!/usr/bin/env node
// A8 "remaining PDF engine parity" packaged-VSIX smoke: drives the PDF editor's DOM in a disposable VS Code profile, exports a copy,
// reads it back with PyMuPDF (pdf_parity_read.py).
//
// Usage (repo root):  node test/vsix_smoke/pdf_parity.mjs [path-to.vsix] [--only STYLE,MARKERS] [--keep] [--shots <dir>]
// Env: DFV_VSCODE_EXECUTABLE, DFV_CODE_CLI, DFV_SMOKE_TIMEOUT_MS (per wait, default 60000), DFV_PYTHON (python with PyMuPDF), DFV_PDFLATEX.
// Fixtures are generated into the profile by fixtures/make_parity_fixtures.py; the files the viewer opens are copies, and every export
// flow checks that the copy's SHA-256 is unchanged. VS Code runs hidden (helpers.mjs vscodeExecutable(); DFV_SHOW_WINDOW=1 shows it).
//
//   STYLE     make "beta" smaller, select the whole first line (several runs), colour it, then bold it: every run takes both
//   MARKERS   (a) bullet larger than its text: list level -> kept once at its size  (b) ZapfDingbats bullet with no text: edit the item
//             text -> glyph unchanged and drawn once, then Numbered list -> typed "1." replaces it  (c) turned bullet: edit the item text
//   SHAPING   Hebrew typed into Latin text -> text_shaping_bidi_mixed with its own message; "fi ffl" typed -> accepted, read back as typed
//   ENCODING  pdfTeX Type1 with no /Encoding and no /ToUnicode: a plain-letter edit is accepted, a typed " is refused as missing_glyph
//   FORMS     the same edit inside a Form XObject, a marked-content span and a gs with opacity: accepted with readback; inherited text spacing is refused with its
//             specific code (never edit_refused, never a protocol error); the outcome is printed
// Prints PASS/FAIL/N/A per check; exit 1 if any FAIL.
import assert from 'node:assert/strict';
import { packagedSmoke, generic, near, norm } from './pdf_packaged_editor.mjs';

const chars = s => [...s.replace(/\s/g, '')].sort().join('');
const HEBREW = 'שלום';

await packagedSmoke(['STYLE', 'MARKERS', 'SHAPING', 'ENCODING', 'FORMS'], 'fixtures/make_parity_fixtures.py', 'pdf_parity_read.py', async h => {
  const { group, run, openDoc, closeDoc, tab, pageReady, selectWord, selectLine, edited, clickTool, until, $, read,
    exportTo, rev, openAt, tryEdit, assertEdited, typeIn, commit } = h;
    // ================================ STYLE ================================
    if (group('STYLE')) {
      const fixture = await openDoc('latin.pdf'), before = read(fixture.dst);
      await tab('edit'); await pageReady();
      let colour;
      await run('STYLE make "beta" smaller (one run)', async () => {
        await selectWord(68, 35);
        await until('A- enabled', async () => !(await $('#stylegroup button[aria-label="Decrease size"]').first().isDisabled()), 15000);
        await edited(() => clickTool('#stylegroup button[aria-label="Decrease size"]'));
      });
      await run('STYLE select the whole first line and colour it', async () => {
        const swatches = await h.frame.evaluate(() => [...document.querySelectorAll('#stylegroup [data-tcolor]')].map(b => b.dataset.tcolor));
        colour = swatches.find(s => { const v = s.split(',').map(Number); return Math.max(...v) - Math.min(...v) > 0.3; });
        assert.ok(colour, `no coloured swatch among ${JSON.stringify(swatches)}`);
        await selectLine();
        await edited(() => clickTool(`#stylegroup [data-tcolor="${colour}"]`));
        return `swatch ${colour}`;
      });
      await run('STYLE select the whole first line again and bold it', async () => {
        await selectLine();
        await edited(() => clickTool('#stylegroup [data-style="bold"]'));
      });
      let out, after;
      await run('STYLE export a copy', async () => { out = await exportTo('style_out.pdf'); after = read(out); assert.equal(after.pages, 1); return 'original SHA-256 unchanged'; });
      if (after) {
        await run('STYLE read back: every run of line 1 has the colour and the bold, lines 2-3 are untouched', async () => {
          const want = colour.split(',').map(v => Math.round(+v * 255));
          const rgb = c => [c >> 16 & 255, c >> 8 & 255, c & 255];
          const centre = s => (s.bbox[1] + s.bbox[3]) / 2; // line 1 is centred near y 35, line 2 near y 49
          const line1 = after.spans.filter(s => s.text.trim() && centre(s) < 42), rest = after.spans.filter(s => s.text.trim() && centre(s) >= 42);
          assert.ok(line1.length >= 2, `line 1 spans: ${JSON.stringify(line1)}`);
          for (const s of line1) assert.ok(rgb(s.color).every((v, i) => Math.abs(v - want[i]) <= 3), `span ${JSON.stringify(s.text)} is ${rgb(s.color)}, wanted ${want}`);
          // a real bold face, or faux bold (the glyphs stroked as well as filled): all of line 1 and nothing else
          const bold = s => /bold/i.test(s.font) || (s.flags & 16);
          const text1 = line1.map(s => s.text).join('');
          assert.ok(line1.every(bold) || chars(after.stroked.join('')) === chars(text1), `line 1 is not all bold: ${JSON.stringify(line1.map(s => [s.text, s.font, s.flags]))}; stroked ${JSON.stringify(after.stroked)}`);
          assert.ok(!rest.some(bold) && rest.every(s => s.color === 0), `lines 2-3 changed: ${JSON.stringify(rest)}`);
          assert.equal(norm(after.lines.map(l => l[1]).join(' ')), norm(before.lines.map(l => l[1]).join(' ')), 'the words changed');
          const beta = after.spans.find(s => s.text.includes('beta') && s.size < 11.5);
          assert.ok(beta, `"beta" kept its smaller size: ${JSON.stringify(after.spans.filter(s => s.text.includes('beta')))}`);
          return `line 1 ${line1.length} span(s) ${rgb(line1[0].color)} ${line1.every(bold) ? 'bold face' : 'faux bold'}; beta ${beta.size} pt`;
        });
      }
      await closeDoc();
    }

    // ================================ MARKERS ================================
    if (group('MARKERS')) {
      const ITEM_WORDS = 'aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj';
      const glyphsOf = (d, face) => d.glyphs.filter(g => g[0].includes(face));
      /** The marker note of the line panel, when one is shown, and what the engine's probe says about the marker under the item. */
      const markerNote = async () => {
        const probed = await h.frame.evaluate(() => ask('probe_text', { page: 0, geo: S.doc.pages[0].geo, x: 80, y: 46 }));
        const shown = await h.frame.evaluate(() => document.querySelector('#editor .emarker .enote')?.innerHTML ?? null);
        return { marker: probed.marker ?? null, shown };
      };

      // (a) a bullet larger than the item text: list level moves the item, the bullet stays once at its own size
      {
        const fixture = await openDoc('marker_big.pdf'), before = read(fixture.dst);
        await tab('edit'); await pageReady();
        await run('MARKERS (a) list level on an item with a 20 pt bullet beside 12 pt text', async () => {
          // there is no level control in the toolbar (typography.js has Bulleted/Numbered only): the same text.reflow it sends, plus format.list.level
          const r = await h.frame.evaluate(async () => {
            const page = 0, geo = S.doc.pages[page].geo, x = 80, y = 46;
            const probe = await ask('probe_text', { page, geo, x, y });
            if (!probe.paragraph) return { ok: false, why: 'no paragraph at the item' };
            const done = await mutate('text.reflow', { page, geo, x, y, expected_revision: S.revision, new_text: probe.paragraph.text, allow_growth: true, format: { list: { kind: 'bullet', level: 1 } } }, r => r.reason);
            return { ok: !!done, toast: document.getElementById('toast').textContent.trim(), revision: S.revision };
          });
          assert.ok(r.ok, `refused or failed: ${JSON.stringify(r)}`);
          assert.equal(r.revision, 1);
          return 'driven through mutate("text.reflow") with format.list.level 1: the toolbar has no level control';
        });
        let after;
        await run('MARKERS (a) export a copy', async () => { after = read(await exportTo('marker_big_out.pdf')); });
        if (after) await run('MARKERS (a) read back: bullet kept once at 20 pt, moved with its item, words kept', async () => {
          const b0 = glyphsOf(before, 'Symbol'), b1 = glyphsOf(after, 'Symbol');
          assert.equal(b0.length, 1); assert.equal(b1.length, 1, `bullets drawn: ${JSON.stringify(b1)} (all glyphs ${JSON.stringify(after.glyphs.slice(0, 6))})`);
          near(b1[0][4], 20, 0.2, 'bullet size'); assert.equal(b1[0][1], b0[0][1], 'the bullet character changed');
          assert.ok(b1[0][2] > b0[0][2] + 5, `the bullet moved with the item: x ${b0[0][2]} -> ${b1[0][2]}`);
          const a = after.glyphs.find(g => g[0].includes('Helvetica') && g[1] === 'a');
          assert.ok(a && a[2] > b1[0][2] + 5, `text starts right of its bullet: ${JSON.stringify(a)}`);
          assert.equal(norm(after.lines.filter(l => l[1].trim() !== b1[0][1]).map(l => l[1]).join(' ')), ITEM_WORDS);
          return `bullet x ${b0[0][2]} -> ${b1[0][2]} at ${b1[0][4]} pt; text x ${a[2]}`;
        });
        await closeDoc();
      }

      // (b) a ZapfDingbats bullet with no text: edit the item text, then switch to a numbered list
      {
        const fixture = await openDoc('marker_zapf.pdf'), before = read(fixture.dst);
        await run('MARKERS (b) the engine names the marker without inventing its text', async () => {
          await tab('edit'); await pageReady();
          const { marker, shown } = await markerNote();
          assert.ok(!marker?.text, `marker text ${JSON.stringify(marker?.text)} would draw an empty <strong>`);
          assert.ok(!shown || !/<strong>\s*<\/strong>/.test(shown), `marker note: ${shown}`);
          return marker ? `probe marker ${JSON.stringify(marker)}` : 'the probe reports no marker for a symbol with no text (nothing to name)';
        });
        await run('MARKERS (b) edit the item text', async () => {
          let shown;
          const r = await tryEdit('aaaa', t => t.replace('aaaa', 'zzzz'), async () => { shown = await h.frame.evaluate(() => document.querySelector('#editor .emarker .enote')?.innerHTML ?? null); });
          assertEdited(r, 'the item text');
          assert.ok(!shown || !/<strong>\s*<\/strong>/.test(shown), `marker note: ${shown}`);
          return shown ? `marker note: ${shown}` : 'the in-place editor shows no marker note (the line panel does)';
        });
        let after;
        await run('MARKERS (b) export a copy', async () => { after = read(await exportTo('marker_zapf_out.pdf')); });
        if (after) await run('MARKERS (b) read back: ZapfDingbats bullet unchanged and drawn once, new text in', async () => {
          const z0 = glyphsOf(before, 'Zapf'), z1 = glyphsOf(after, 'Zapf');
          assert.equal(z1.length, 1, `bullets drawn: ${JSON.stringify(z1)}`);
          assert.deepEqual(z1[0].slice(0, 2), z0[0].slice(0, 2), 'the bullet glyph changed');
          near(z1[0][2], z0[0][2], 0.3, 'bullet x'); near(z1[0][3], z0[0][3], 0.3, 'bullet y');
          assert.ok(after.text.includes('zzzz') && !after.text.includes('aaaa'), `text: ${JSON.stringify(after.text)}`);
          return JSON.stringify(z1[0]);
        });
        await closeDoc();

        await openDoc('marker_zapf.pdf', 'marker_zapf_num.pdf');
        await tab('edit'); await pageReady();
        await run('MARKERS (b) switch the item to a numbered list', async () => {
          await selectWord(70, 46);
          await until('Numbered list enabled', async () => !(await $('button[aria-label="Numbered list"]').first().isDisabled()), 15000);
          await edited(() => clickTool('button[aria-label="Numbered list"]'));
        });
        let num;
        await run('MARKERS (b) export the numbered copy', async () => { num = read(await exportTo('marker_zapf_num_out.pdf')); });
        if (num) await run('MARKERS (b) read back: typed "1." replaces the symbol, no stray copy', async () => {
          assert.equal(glyphsOf(num, 'Zapf').length, 0, `the symbol is still drawn: ${JSON.stringify(glyphsOf(num, 'Zapf'))}`);
          const ones = num.lines.filter(l => /^1\.(\s|$)/.test(l[1].trim()));
          assert.equal(ones.length, 1, `lines: ${JSON.stringify(num.lines.map(l => l[1]))}`);
          assert.equal(norm(num.lines.map(l => l[1]).join(' ').replace(/^1\.\s*/, '')), ITEM_WORDS);
          assert.equal((num.text.match(/1\./g) || []).length, 1, 'a second "1." was drawn');
          return JSON.stringify(ones[0][1]);
        });
        await closeDoc();
      }

      // (c) a turned bullet beside the item: its text is edited around it
      {
        const fixture = await openDoc('marker_turned.pdf', 'marker_turned.pdf'), before = read(fixture.dst);
        await run('MARKERS (c) edit the text of an item with a turned bullet', async () => {
          assertEdited(await tryEdit('aaaa', t => t.replace('aaaa', 'zzzz')), 'the item text');
        });
        let after;
        await run('MARKERS (c) export a copy', async () => { after = read(await exportTo('marker_turned_out.pdf')); });
        if (after) await run('MARKERS (c) read back: bullet still turned in place and drawn once, new text in', async () => {
          const s0 = glyphsOf(before, 'Symbol'), s1 = glyphsOf(after, 'Symbol');
          assert.deepEqual(s1, s0, 'turned marker position, size, glyph or direction changed');
          assert.equal(s1.length, 1, `bullets drawn: ${JSON.stringify(s1)}`);
          near(s1[0][2], s0[0][2], 0.3, 'bullet x'); near(s1[0][3], s0[0][3], 0.3, 'bullet y');
          assert.ok(after.text.includes('zzzz') && !after.text.includes('aaaa'), `text: ${JSON.stringify(after.text)}`);
          return JSON.stringify(s1[0]);
        });
        await closeDoc();
      }
    }

    // ================================ SHAPING ================================
    if (group('SHAPING')) {
      const fixture = await openDoc('latin.pdf', 'shaping.pdf'), before = read(fixture.dst);
      let orig;
      await run('SHAPING Hebrew typed into a Latin paragraph is refused by name, with its own message', async () => {
        assert.equal(await openAt('Alpha'), 'inplace', 'the paragraph editor opens in place');
        const typed = await typeIn(t => t.replace('delta', `delta ${HEBREW}`));
        orig = typed.orig;
        assert.ok(typed.refusal, 'no refusal was shown');
        const status = (await $('.ipstatus').first().innerText()).trim();
        assert.equal(typed.refusal.code, 'text_shaping_bidi_mixed', `${typed.refusal.code}: ${typed.refusal.message}`);
        assert.ok(!generic(typed.refusal.code), 'generic code');
        // fallback.rs: "This text mixes writing directions or carries direction controls, so its order would have to be rearranged; nothing was changed."
        assert.ok(/mixes writing directions/.test(status), `status text: ${JSON.stringify(status)}`);
        assert.ok(await $('#ipsave').isDisabled(), 'Apply must be disabled');
        assert.equal(await rev(), 0, 'no edit was recorded');
        return JSON.stringify(status.slice(0, 120));
      });
      await run('SHAPING "fi ffl" typed into the same text is accepted', async () => {
        const typed = await typeIn(() => orig.replace('delta', 'fi ffl'));
        assert.equal(typed.refusal, null, `refused: ${JSON.stringify(typed.refusal)}`);
        const done = await commit();
        assert.equal(done.kind, 'accepted', JSON.stringify(done));
      });
      let after;
      await run('SHAPING export a copy', async () => { after = read(await exportTo('shaping_out.pdf')); });
      if (after) await run('SHAPING read back: "fi ffl" is there as typed, not as ligature glyphs', async () => {
        const all = norm(after.lines.map(l => l[1]).join(' '));
        assert.ok(all.includes('gamma fi ffl'), `lines: ${JSON.stringify(after.lines.map(l => l[1]))}`);
        assert.ok(!/[\uFB00-\uFB06]/.test(after.text), 'a ligature code point was written');
        assert.ok(!after.text.includes(HEBREW), 'the refused text reached the file');
        assert.equal(all.replace('fi ffl', 'delta'), norm(before.lines.map(l => l[1]).join(' ')), 'other words changed');
        return JSON.stringify(all);
      });
      await closeDoc();
    }

    // ================================ ENCODING ================================
    if (group('ENCODING')) {
      const fixture = await openDoc('enc_pdftex.pdf'), before = read(fixture.dst);
      let orig;
      await run('ENCODING a typed " in a pdfTeX font with no /Encoding and no /ToUnicode is refused by name', async () => {
        const opened = await openAt('quick');
        assert.equal(opened, 'inplace', `the paragraph editor: ${JSON.stringify(opened)}`);
        const typed = await typeIn(t => t.replace('lazy dog', 'lazy "dog"'));
        orig = typed.orig;
        assert.ok(typed.refusal, `no refusal was shown (original ${JSON.stringify(orig)})`);
        const status = (await $('.ipstatus').first().innerText()).trim();
        assert.ok(!generic(typed.refusal.code), `generic code ${typed.refusal.code}: ${typed.refusal.message}`);
        // CMR has a closing double quote at 0x22 and no straight one
        assert.equal(typed.refusal.code, 'missing_glyph', `${typed.refusal.code}: ${typed.refusal.message}`);
        assert.ok(/cannot encode/.test(status), `status text: ${JSON.stringify(status)}`);
        assert.ok(await $('#ipsave').isDisabled(), 'Apply must be disabled');
        assert.equal(await rev(), 0);
        return JSON.stringify(status.slice(0, 120));
      });
      await run('ENCODING a plain-letter edit in the same font is accepted', async () => {
        const typed = await typeIn(() => orig.replace('lazy dog', 'lazy god'));
        assert.equal(typed.refusal, null, `refused: ${JSON.stringify(typed.refusal)}`);
        const done = await commit();
        assert.equal(done.kind, 'accepted', JSON.stringify(done));
      });
      let after;
      await run('ENCODING export a copy', async () => { after = read(await exportTo('enc_pdftex_out.pdf')); });
      if (after) await run('ENCODING read back: the new word is there in the same font, the rest is unchanged', async () => {
        const inOrder = d => norm([...d.lines].sort((a, b) => a[0][1] - b[0][1]).map(l => l[1]).join(' ')); // down the page; the rewritten rows are drawn last
        const all = inOrder(after);
        assert.ok(all.includes('lazy god') && !all.includes('lazy dog'), `lines: ${JSON.stringify(after.lines.map(l => l[1]))}`);
        assert.ok(!after.text.includes('"') && !/[\u201C\u201D]/.test(after.text), 'the refused quote reached the file');
        assert.ok(after.spans.every(s => /CMR10/.test(s.font) || !s.text.trim()), `fonts: ${JSON.stringify([...new Set(after.spans.map(s => s.font))])}`);
        assert.ok(all.includes('A second short line stays untouched.'));
        assert.equal(all.replace('lazy god', 'lazy dog'), inOrder(before), 'other words changed');
        return JSON.stringify(all.slice(0, 80));
      });
      await closeDoc();
    }

    // ================================ FORMS ================================
    if (group('FORMS')) {
      const outcomes = [];
      for (const [label, file] of [['Form XObject drawn once', 'form_xobject.pdf'], ['marked-content span', 'form_marked.pdf'], ['gs with opacity 0.5', 'form_gs.pdf']]) {
        const fixture = await openDoc(file), before = read(fixture.dst), outName = file.replace('.pdf', '_out.pdf');
        await run(`FORMS ${label}: edit "beta" -> "bbbb" is accepted with independent readback`, async () => {
          const r = await tryEdit('Alpha', t => t.replace('beta', 'bbbb'));
          assertEdited(r, label);
          const after = read(await exportTo(outName));
          const all = norm(after.lines.map(l => l[1]).join(' '));
          assert.ok(all.includes('Alpha bbbb gamma delta') && !all.includes('beta'), `lines: ${JSON.stringify(after.lines.map(l => l[1]))}`);
          assert.equal(all.replace('bbbb', 'beta'), norm(before.lines.map(l => l[1]).join(' ')), 'other words changed');
          // the owning construct is kept: the font and the size survive, and the text is drawn once
          assert.equal((after.text.match(/bbbb/g) || []).length, 1, 'the new word is drawn more than once');
          assert.ok(after.spans.every(s => !s.text.trim() || s.size === 12), `sizes: ${JSON.stringify(after.spans.map(s => s.size))}`);
          assert.deepEqual(after.opacity, before.opacity, 'text opacity changed');
          assert.deepEqual(after.tags, before.tags, 'marked-content language or nesting changed');
          if (file === 'form_xobject.pdf') assert.ok(after.forms > 0, 'form ownership lost');
          outcomes.push(`${label}: accepted`);
          return 'ACCEPTED, read back as typed';
        });
        await closeDoc();
      }
      await openDoc('form_inherited.pdf');
      await run('FORMS inherited text spacing refuses by name', async () => {
        const r = await tryEdit('Alpha', t => t.replace('beta', 'bbbb'));
        assert.equal(r.kind, 'refused');
        assert.equal(r.code, 'form_state_unsupported');
        assert.equal(await rev(), 0);
      });
      await closeDoc();
      console.log(`FORMS outcomes: ${outcomes.join('; ') || '(none)'}`);
    }
});
