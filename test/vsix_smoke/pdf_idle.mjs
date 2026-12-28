// Processor use and memory of the packaged extension with one PDF open and nothing happening.
//   IDLE=a.pdf node test/vsix_smoke/pdf_idle.mjs OUT.vsix      a minute to settle, then a minute measured
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { packagedSmoke } from './pdf_packaged_editor.mjs';

const file = process.env.IDLE;
assert.ok(file, 'IDLE names the PDF to open');
const wait = s => new Promise(r => setTimeout(r, s * 1000));
let root;
const log = console.log;
console.log = (...a) => { root ??= /^profile (\S+)/.exec(String(a[0]))?.[1]; log(...a); };
/** Every process of this test's VS Code: pid -> [processor seconds, MB, engine or not]. */
const usage = () => new Map(execFileSync('ps', ['-Awwo', 'pid=,time=,rss=,command='], { encoding: 'utf8' }).split('\n').filter(l => l.includes(root)).map(l => {
  const [, pid, time, rss, command] = /^\s*(\d+)\s+(\S+)\s+(\d+)\s+(.*)$/.exec(l);
  return [pid, [time.split(':').reduce((s, v) => s * 60 + +v, 0), rss / 1024, /dfv-pdf/.test(command)]];
}));
await packagedSmoke(['IDLE'], 'fixtures/make_p11_p13_fixtures.py', 'pdf_tags_read.py', async h => {
  await h.run('IDLE a long PDF open and untouched', async () => {
    await h.openDoc(file, 'idle.pdf');
    try {
      const pages = await h.frame.evaluate(() => S.doc.pages.length);
      await wait(60);
      const a = usage(), t = Date.now(); await wait(60);
      const b = usage(), seconds = (Date.now() - t) / 1000;
      const part = engine => { let cpu = 0, mb = 0; for (const [pid, [s, m, e]] of b) if (e === engine) { cpu += s - (a.get(pid)?.[0] ?? 0); mb += m; } return [100 * cpu / seconds, mb]; };
      const [engine, app] = [part(true), part(false)];
      assert.ok(engine[1] > 0, 'the PDF program was not found among the processes');
      log(`${pages} pages: PDF program ${engine[0].toFixed(2)}% processor, ${engine[1].toFixed(0)} MB; VS Code with the extension ${app[0].toFixed(2)}%, ${app[1].toFixed(0)} MB`);
      assert.ok(engine[0] < 1, 'the PDF program works while nothing happens');
    } finally { await h.closeDoc(); }
  });
});
