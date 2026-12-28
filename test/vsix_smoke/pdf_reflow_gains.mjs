#!/usr/bin/env node
// node test/vsix_smoke/pdf_reflow_gains.mjs <candidate.vsix> [--only RE-5]
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import { packagedSmoke, near, norm } from './pdf_packaged_editor.mjs';

const groups = ['RE-1', 'RE-2', 'RE-2B', 'RE-3', 'RE-4', 'RE-5', 'RE-5S', 'RE-6', 'RE-7'];
const text = p => norm(p.lines.map(line => line[2]).join(' '));
const groupRows = p => {
  const rows = new Map();
  for (const w of p.words) {
    const key = w.slice(5, 7).join('/');
    if (!rows.has(key)) rows.set(key, []);
    rows.get(key).push(w);
  }
  return [...rows.values()].map(row => row.sort((a, b) => a[0] - b[0]));
};

function nearestOffset(g, choices) {
  assert.ok(choices.length, 'missing companion glyph');
  const distance = c => Math.hypot(c.x - g.x, c.y - g.y);
  const c = choices.reduce((a, b) => distance(a) < distance(b) ? a : b);
  return [g.x - c.x, g.y - c.y];
}

function checkMath(before, after, opaque) {
  const math = p => p.glyphs.filter(g => /CMMI|CMSY|CMEX/.test(g.font));
  const signature = g => [g.font, g.glyph, g.size].join('/');
  const old = math(before), next = math(after);
  assert.ok(old.length >= 3);
  assert.deepEqual(next.map(signature).sort(), old.map(signature).sort(), 'math glyphs changed');
  assert.ok(old.some(g => !next.some(n => signature(n) === signature(g) && Math.abs(n.x - g.x) < 0.1 && Math.abs(n.y - g.y) < 0.1)), 'no math moved');
  const offsets = (p, g, choices) => nearestOffset(g, p.glyphs.filter(c => c !== g && choices(c, g)));
  const compare = (a, b) => a.forEach((v, i) => near(v, b[i], 0.16, 'math attachment offset'));
  if (opaque) {
    const symbols = p => math(p).filter(g => /CMSY/.test(g.font));
    const a = symbols(before), b = symbols(after);
    assert.ok(a.length >= 3);
    const left = (c, g) => !/CMSY/.test(c.font) && c.x < g.x && g.x - c.x < 20 && Math.abs(c.y - g.y) < 8;
    a.forEach((g, i) => compare(offsets(before, g, left), offsets(after, b[i], left)));
    return;
  }
  for (const [mark, owner, small] of [['ˆ', 'θ', false], ['˜', 'θ', false], ['∑', 'n', true], ['∫', 'x', true]]) {
    const attachment = p => {
      const g = p.glyphs.find(c => c.char === mark);
      assert.ok(g, 'missing math mark ' + mark);
      return offsets(p, g, c => c.char === owner && (!small || c.size < 8));
    };
    compare(attachment(before), attachment(after));
  }
  // The underline rule and its x travel together, including when a whole row moves.
  const underline = p => {
    const candidates = p.graphics.flatMap(([, [x, y, x1, y1]]) =>
      p.glyphs.filter(g => g.char === 'x' && g.size > 8 && Math.abs(x - g.x) < 1 && y >= g.y && y - g.y < 5)
        .map(g => [x - g.x, y - g.y, x1 - x, y1 - y]));
    assert.ok(candidates.length >= 2, 'missing owned underline');
    return candidates.sort((a, b) => a[0] - b[0]);
  };
  const a = underline(before), b = underline(after);
  assert.equal(a.length, b.length);
  a.forEach((v, i) => compare(v, b[i]));
}

await packagedSmoke(groups, 'fixtures/make_reflow_fixtures.py', 'pdf_reflow_read.py', async h => {
  const { $, group, run, until, openDoc, closeDoc, read, openAt, typeIn, commit, rev, exportTo, edited, isOriginal } = h;
  const exercise = async (id, file, action) => {
    if (!group(id)) return;
    await run(id + ' ' + file, async () => {
      const original = await openDoc(file + '.pdf', id + '-' + file + '.pdf');
      try { await action(read(original.dst), original); } finally { await closeDoc(); }
    });
  };
  const answered = () => h.frame.evaluate(() => {
    const d = S.draft;
    return d && !d.pending && d.answered === d.gen && (d.refusal?.code || (d.token && d.readyGen === d.gen && 'ready'));
  });
  const draft = async (key, change) => {
    assert.equal(await openAt(key), 'inplace');
    const typed = await typeIn(change);
    return { source: typed.orig, wanted: change(typed.orig), decision: await answered() };
  };
  let output = 0;
  const exported = async () => read(await exportTo('edited-' + (++output) + '.pdf'));
  const apply = async () => {
    if (await $('#ipfallback').isVisible()) await $('#ipfallback').click();
    assert.equal((await commit()).kind, 'accepted');
    return exported();
  };
  const accepted = async (key, change) => {
    const step = await draft(key, change);
    assert.equal(step.decision, 'ready');
    return (await apply())[0];
  };
  const refused = async (key, change, reason) => {
    const before = await rev();
    const step = await draft(key, change);
    assert.equal(step.decision, reason);
    assert.ok(await $('#ipsave').isDisabled());
    assert.equal(await rev(), before);
  };
  await exercise('RE-1', 're1_justified', async ([before]) => {
    const grown = await accepted('estimate', t => t.replace('steady share', 'steady and predictable share'));
    assert.match(text(grown), /steady and predictable share/);
    const pair = (p, a, b) => {
      const first = p.glyphs.find(g => g.char === a), last = p.glyphs.find(g => g.char === b);
      assert.ok(first && last && first.x < last.x && last.x - first.x < 35);
      near(first.y, last.y, 0.4, 'inline expression split');
    };
    for (const [a, b] of [['α', 'β'], ['γ', 'δ'], ['ϵ', 'ζ'], ['η', 'θ'], ['λ', 'µ']]) {
      pair(grown, a === 'ϵ' && !before.glyphs.some(g => g.char === a) ? 'ε' : a, b);
    }
    const restored = await accepted('estimate', t => t.replace('steady and predictable share', 'steady share'));
    assert.equal(text(restored), text(before));
    const rows = p => [...new Set(p.glyphs.filter(g => /CMR/.test(g.font)).map(g => g.y))];
    assert.equal(rows(restored).length, rows(before).length, 'shortening retained an extra row');
  });
  for (const [id, file, opaque] of [['RE-2', 're2_marks', false], ['RE-2B', 're2b_symbols', true]]) {
    await exercise(id, file, async ([before]) => {
      const after = await accepted('estimate', t => {
        if (opaque) assert.match(norm(t), /so a b stays near x y for/);
        return t.replace('steady', 'steady and sure');
      });
      assert.match(text(after), /steady and sure/);
      checkMath(before, after, opaque);
      if (opaque) await refused('estimate', t => t.replace(' a b', ' c b'), 'paragraph_opaque_symbol');
      else await refused('second', t => t.replace('second', 'second long'), 'paragraph_obstacle');
    });
  }
  const growth = ' and some more words that run on over two further rows of the same width';
  for (const file of ['re3_box', 're3_picture', 're3_stamp', 're3_partial']) {
    await exercise('RE-3', file, async ([before]) => {
      if (file === 're3_partial') return refused('aaaa', t => t + growth, 'paragraph_obstacle');
      const after = await accepted('aaaa', t => t + growth);
      assert.equal(text(after), text(before).replace(' page 1', growth + ' page 1'));
      assert.deepEqual(after.images, before.images);
      assert.deepEqual(after.graphics, before.graphics);
      assert.equal(after.outside, before.outside, 'pixels outside the paragraph changed');
      if (file === 're3_stamp') assert.equal(after.raster, before.raster, 'text painted over opaque stamp');
      else assert.notEqual(after.raster, before.raster, 'edit invisible');
    });
  }
  await exercise('RE-4', 're4_stretch', async ([before]) => {
    const after = await accepted('simple', t => t.replace('payments', 'commitments'));
    const joined = p => text(p).replace(/(\w)- (?=[a-z])/g, '$1'); // rows break elsewhere, so other words are hyphenated
    assert.equal(joined(after), joined(before).replace('payments', 'commitments'));
    const body = p => groupRows(p).filter(r => r[0][1] < p.words.find(w => w[4] === 'second')[1] - 4);
    const rows = body(after), old = body(before);
    assert.ok(rows.length > 3 && old.length > 3);
    const gaps = row => row.slice(1).map((w, i) => w[0] - row[i][2]);
    const sourceGaps = old.slice(0, -1).flatMap(gaps).sort((a, b) => a - b);
    const width = sourceGaps[Math.floor(sourceGaps.length / 2)];
    // The .tex declares a 200 TeX-point measure (PDF points use 72 / 72.27).
    for (const row of rows.slice(0, -1)) {
      near(row.at(-1)[2], (60 + 200) * 72 / 72.27, 2, 'justified right edge');
      assert.ok(gaps(row).every(g => g <= width * 3.5 + 0.3), 'overstretched word gap');
    }
  });
  await exercise('RE-5', 're5_book', async (before, original) => {
    const step = await draft('aaaa', t => t + ' pppp qqqq rrrr ssss tttt uuuu vvvv wwww xxxx yyyy zzzz');
    assert.equal(step.decision, 'paragraph_obstacle');
    assert.equal(await rev(), 0);
    assert.ok(await $('#ipsave').isDisabled());
    const next = $('#ipnextpage');
    const offeredRows = await h.frame.evaluate(() => S.draft.refusal.continueRows);
    assert.ok(Number.isInteger(offeredRows) && offeredRows > 0);
    assert.match(await next.innerText(), /Continue on the next page/);
    await next.click();
    await until('continuation prepared', () => h.frame.evaluate(() => S.draft?.readyGen === S.draft?.gen && !S.draft.refusal));
    await until('preview of page 2', async () => (await $('#page-1 .ippreview.ipmore').count()) === 1);
    const pages = await apply();
    assert.equal(pages.length, 2);
    const [one, two] = pages;
    const fixed = s => /^(head|intro|next one|next two|page [12] of 2)$/.test(s);
    const carried = two.lines.filter(r => !fixed(r[2]));
    assert.equal(carried.length, offeredRows);
    assert.ok(one.lines.some(r => !fixed(r[2])));
    assert.ok(one.lines.filter(r => !fixed(r[2])).every(r => r[0] <= 232.1), 'text encroaches on the footer');
    assert.equal(norm([...one.lines, ...two.lines].filter(r => !fixed(r[2])).map(r => r[2]).join(' ')), norm(step.wanted));
    const line = (p, s) => { const matches = p.lines.filter(r => r[2] === s); assert.equal(matches.length, 1); return matches[0]; };
    for (const [i, p] of [one, two].entries()) {
      for (const s of i ? ['head', 'page 2 of 2'] : ['head', 'intro', 'page 1 of 2']) assert.deepEqual(line(p, s), line(before[i], s));
    }
    near(carried[0][0], line(before[1], 'next one')[0], 0.1, 'carried baseline');
    for (const s of ['next one', 'next two']) {
      const old = line(before[1], s), shifted = line(two, s);
      near(shifted[0] - old[0], offeredRows * 14, 0.1, 'next-page content displacement');
      near(shifted[1], old[1], 0.1, 'next-page left edge');
    }
    await edited(() => $('#undo').click());
    const undo = await exportTo('undo-book.pdf');
    assert.deepEqual(read(undo), before, 'undo must restore both pages, including every rendered pixel');
    await isOriginal(original.original, 'undo must restore original PDF bytes');
  });
  // With "Adjust text" on, the same text goes on unasked, and the file gets no page more.
  await exercise('RE-5S', 're5_book', async (before, original) => {
    const adjust = on => h.frame.evaluate(v => { FIT.text = v; }, on);
    await adjust(true);
    try {
      const step = await draft('aaaa', t => t + ' pppp qqqq rrrr ssss tttt uuuu vvvv wwww xxxx yyyy zzzz');
      assert.equal(step.decision, 'ready');
      assert.ok(await $('#ipnextpage').isHidden());
      assert.match(await h.frame.evaluate(() => document.querySelector('.ipstatus').textContent), /also changes page 2/);
      const pages = await apply();
      assert.equal(pages.length, before.length);
      const fixed = s => /^(head|intro|next one|next two|page [12] of 2)$/.test(s);
      assert.equal(norm(pages.flatMap(p => p.lines).filter(r => !fixed(r[2])).map(r => r[2]).join(' ')), norm(step.wanted));
      await edited(() => $('#undo').click());
      await isOriginal(original.original, 'undo must restore original PDF bytes');
    } finally { await adjust(false); }
  });
  for (const file of ['re6_clip', 're6_form']) {
    await exercise('RE-6', file, async ([before]) => {
      const after = await accepted('Alpha', t => t.replace('beta', 'zeta'));
      assert.equal(text(after), text(before).replace('beta', 'zeta'));
      assert.deepEqual(after.graphics, before.graphics);
      assert.equal(after.outside, before.outside);
    });
  }
  for (const file of ['re7', 're7_donor']) {
    await exercise('RE-7', file, async ([before]) => {
      const after = await accepted('Hello', t => t.replace('Hello', 'Hello ş€'));
      assert.equal(text(after), text(before).replace('Hello', 'Hello ş€'));
      const original = before.glyphs.find(g => g.char === 'H');
      const kept = after.glyphs.find(g => g.char === 'H');
      const family = s => s.replace(/^[A-Z]{6}\+/, '');
      assert.equal(family(kept.font), family(original.font));
      const signature = g => [family(g.font), g.char, g.size].join('/');
      assert.deepEqual(after.glyphs.filter(g => !['ş', '€'].includes(g.char)).map(signature).sort(),
        before.glyphs.map(signature).sort(), 'original glyph faces, sizes or text changed');
      for (const c of ['ş', '€']) {
        const matches = after.glyphs.filter(g => g.char === c);
        assert.equal(matches.length, 1);
        near(matches[0].size, original.size, 0.1, 'inserted glyph size');
        near(matches[0].y, original.y, 0.1, 'inserted glyph baseline');
        assert.ok(after.fonts.some(([name, embedded]) => embedded && family(name) === family(matches[0].font)), 'inserted face is not embedded');
      }
    });
  }
});
