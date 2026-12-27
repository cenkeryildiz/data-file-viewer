// Every zoom shows at least one image pixel per screen pixel, on a page and in the preview of an open edit.
//   node test/vsix_smoke/pdf_sharpness.mjs OUT.vsix      SHARP=a.pdf:b.pdf adds local files
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import path from 'node:path';
import { packagedSmoke } from './pdf_packaged_editor.mjs';

await packagedSmoke(['SHARP'], 'fixtures/make_p11_p13_fixtures.py', 'pdf_tags_read.py', async h => {
  if (!h.group('SHARP')) return;
  const long = path.join(h.fx, 'long.pdf'); // past the largest image side from 100% on
  execFileSync(process.env.DFV_FIXTURE_PYTHON ?? 'python3', ['-I', '-c', 'import pymupdf,sys\nd=pymupdf.open(); p=d.new_page(width=300,height=6000)\nfor y in range(40,6000,40): p.insert_text((20,y),f"row {y}")\nd.save(sys.argv[1])', long]);
  /** Zoom, then wait until everything on screen is sharp; answers the time taken, or the lowest ratio after `ms`. */
  const sharp = (z, ms = 12000) => h.frame.evaluate(async ([z, ms]) => {
    setZoom(z, undefined, true);
    const t = performance.now(), stage = document.querySelector('#stage').getBoundingClientRect();
    const seen = e => { const b = e.getBoundingClientRect(); return b.width > 0 && b.right > stage.left && b.left < stage.right && b.bottom > stage.top && b.top < stage.bottom; };
    const ratio = i => i?.naturalWidth ? i.naturalWidth / (i.getBoundingClientRect().width * devicePixelRatio) : 0;
    let low = 0;
    while (performance.now() - t < ms) {
      await new Promise(r => setTimeout(r, 50));
      const parts = [];
      for (const w of document.querySelectorAll('#pages > *')) {
        if (!/^page-\d+$/.test(w.id) || !seen(w)) continue;
        const cells = [...w.querySelectorAll(':scope > .tiles > .tile')].filter(seen);
        parts.push(...(cells.length ? cells.map(c => ratio(c.querySelector('img'))) : [ratio(w.querySelector(':scope > img'))]));
      }
      low = parts.length ? Math.min(...parts) : 0;
      if (low >= 0.99) return { z, ms: Math.round(performance.now() - t), parts: parts.length };
    }
    return { z, low: +low.toFixed(3) };
  }, [z, ms]);
  const files = ['tagged.pdf', long, ...(process.env.SHARP?.split(':') ?? [])];
  for (const [n, file] of files.entries()) await h.run(`SHARP file ${n}, 50% to 800%`, async () => {
    await h.openDoc(file, `s${n}.pdf`);
    try {
      const got = []; for (const z of [0.5, 1, 2, 3, 5, 8]) got.push(await sharp(z));
      const note = got.map(g => `${g.z * 100}%: ${g.low === undefined ? `${g.ms} ms, ${g.parts} parts` : `SOFT ${g.low}`}`).join('; ');
      assert.ok(got.every(g => g.low === undefined), note);
      return note;
    } finally { await h.closeDoc(); }
  });
  await h.run('SHARP the preview of an open edit at 500%', async () => {
    await h.openDoc('tagged.pdf', 'edit.pdf');
    try {
      assert.equal(await h.openAt('aaaa'), 'inplace');
      await h.typeIn(() => 'aaaa bbbb cccc eeee');
      await h.frame.evaluate(() => setZoom(5, undefined, true));
      const low = () => h.frame.evaluate(() => { const r = [...document.querySelectorAll('img[src^="data:image/png"]')].filter(i => i.naturalWidth && i.getBoundingClientRect().width > 0).map(i => i.naturalWidth / (i.getBoundingClientRect().width * devicePixelRatio)); return r.length ? Math.min(...r) : 0; });
      // the picture is asked for again with the next change
      await h.$('#editor .iptext').press('End'); await h.page.keyboard.type('f');
      await h.until('a sharp preview', async () => (await low()) >= 0.99, 10000).catch(async () => { throw Error(`the preview stays at ${(await low()).toFixed(3)}`); });
    } finally { await h.closeDoc(); }
  });
});
