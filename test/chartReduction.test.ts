// G3: above the cap a chart is x buckets (mean, min, max); a zoom re-reads its range and gets exact points back; R draws the same buckets.
import vscodeStub from './stress/stubs/vscode';
import test from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { ChartPanel } from '../src/chartPanel';
import { seriesColumns } from '../src/chartDetail';
import { NativeDocument } from '../src/backend/nativeDocument';

const worker = process.env.DFV_TABLE_WORKER;
const HELPERS = path.join(process.env.DFV_R_HELPERS_DIR ?? '/Users/macc/Desktop/Kod/Projects/R/Time_Series_Plotting/helpers', 'helpers_echarts.R');

test('a reduced result maps mean, min and max per series; an exact one maps by name', () => {
  assert.deepEqual(seriesColumns(['x', 'a', '_dfv_min_0', '_dfv_max_0', 'b', '_dfv_min_1', '_dfv_max_1'], ['a', 'b'], true),
    [{ mean: 1, min: 2, max: 3 }, { mean: 4, min: 5, max: 6 }]);
  assert.deepEqual(seriesColumns(['x', 'b', 'a'], ['a'], false), [{ mean: 2, min: -1, max: -1 }]);
});

test('only a reduced chart re-reads, and only for a finite ordered range; the reply carries the sequence number', async () => {
  let receive!: (m: unknown) => void;
  const posted: any[] = [];
  const window = vscodeStub.window as any, create = window.createWebviewPanel;
  window.createWebviewPanel = () => ({ title: '', viewColumn: 2, reveal() {}, dispose() {}, onDidDispose: () => ({ dispose() {} }),
    webview: { html: '', cspSource: 'c', asWebviewUri: (u: unknown) => u, onDidReceiveMessage: (f: typeof receive) => { receive = f; return { dispose() {} }; },
      postMessage: async (m: unknown) => { posted.push(m); return true; } } });
  try {
    const panel = new ChartPanel(vscodeStub.Uri.file(os.tmpdir()) as any, 'x');
    panel.reveal('x', { command: 'chart' });
    receive({ command: 'chartZoom', seq: 1, range: [0, 1] });
    const asked: unknown[] = [];
    panel.rerun = async range => { asked.push(range); return { command: 'chartRange' }; };
    for (const range of [[5, 1], [0, Infinity], [0], 'all', [NaN, 1]]) receive({ command: 'chartZoom', seq: 2, range });
    receive({ command: 'chartZoom', seq: 'x', range: [0, 1] });
    receive({ command: 'chartZoom', seq: 3, range: [0, 1] });
    receive({ command: 'chartZoom', seq: 4, range: null });
    await new Promise(r => setImmediate(r));
    assert.deepEqual(asked, [[0, 1], undefined]);
    assert.deepEqual(posted.filter(m => m.command === 'chartRange').map(m => m.seq), [3, 4]);
  } finally { window.createWebviewPanel = create; }
});

const N = 20_000;
const START = Date.UTC(2020, 0, 1);
/** Minutes of data with one spike, one dip and some gaps in y. */
function writeFixture(dir: string): string {
  const csv = path.join(dir, 'series.csv'), lines = ['t,y'];
  for (let i = 0; i < N; i++) {
    const y = i === 7777 ? 5000 : i === 12_345 ? -4000 : i % 997 === 0 ? '' : Math.round(Math.sin(i / 50) * 1000) / 8;
    lines.push(`${new Date(START + i * 60_000).toISOString().replace('T', ' ').slice(0, 19)},${y}`);
  }
  fs.writeFileSync(csv, lines.join('\n') + '\n');
  return csv;
}
async function reducedChart(dir: string, csv: string) {
  const doc = await NativeDocument.open({ executable: worker!, env: { ...process.env, DFV_TABLE_STATE_DIR: path.join(dir, 'state') } }, csv);
  return { doc, sql: 'select * from series' };
}
const num = (v: unknown) => (v === null || v === undefined ? null : Number(v));

test('native: a series above the cap is reduced with its extremes kept, and a zoomed range is exact again', { skip: !worker, timeout: 60000 }, async () => {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'dfv-g3-')));
  const csv = writeFixture(dir), before = fs.readFileSync(csv);
  const { doc, sql } = await reducedChart(dir, csv);
  try {
    const all = await doc.runChartQuery(sql, 't', ['y'], false, 5000);
    assert.equal(all.reducedFrom, N);
    assert.equal(all.truncated, false);
    assert.ok(all.rows.length <= 2000 && all.rows.length > 1000, `${all.rows.length} buckets`);
    assert.equal(Math.max(...all.rows.map(r => num(r[3]) ?? -Infinity)), 5000);
    assert.equal(Math.min(...all.rows.map(r => num(r[2]) ?? Infinity)), -4000);
    const range: [number, number] = [START + 7700 * 60_000, START + 7900 * 60_000];
    const zoom = await doc.runChartQuery(sql, 't', ['y'], false, 5000, false, false, false, false, range);
    assert.equal(zoom.reducedFrom, undefined, 'an exact view');
    assert.equal(zoom.rows.length, 201);
    assert.ok(zoom.rows.some(r => num(r[1]) === 5000));
    const exact = await doc.runChartQuery(sql, 't', ['y'], false, N);
    assert.equal(exact.reducedFrom, undefined, 'the cap itself is not reduced');
    assert.equal(exact.rows.length, N);
  } finally {
    await doc.close();
    assert.deepEqual(fs.readFileSync(csv), before, 'source unchanged');
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// The R mirror is read, never sourced whole: only .bucket_reduce is evaluated.
const R = fs.existsSync(HELPERS) && spawnSync('Rscript', ['--version']).status === 0;
test('R and the viewer reduce one shared fixture to the same buckets', { skip: !worker ? 'name DFV_TABLE_WORKER' : R ? false : 'Rscript or the R helpers are not here', timeout: 120000 }, async () => {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'dfv-g3r-')));
  const csv = writeFixture(dir);
  const { doc, sql } = await reducedChart(dir, csv);
  try {
    const viewer = await doc.runChartQuery(sql, 't', ['y'], false, 5000);
    const script = path.join(dir, 'reduce.R'), out = path.join(dir, 'r.csv');
    fs.writeFileSync(script, `a <- commandArgs(TRUE)
for (e in parse(a[1], encoding = "UTF-8")) if (is.call(e) && identical(e[[1]], as.name("<-")) && identical(e[[2]], as.name(".bucket_reduce"))) eval(e)
d <- read.csv(a[2])
r <- .bucket_reduce(as.numeric(as.POSIXct(d$t, tz = "UTC")) * 1000, d$y)
write.table(format(as.data.frame(r), digits = 17, trim = TRUE, scientific = FALSE), a[3], sep = ",", row.names = FALSE, quote = FALSE)
`);
    execFileSync('Rscript', ['--vanilla', script, HELPERS, csv, out], { env: { ...process.env, LANG: 'en_US.UTF-8', LC_ALL: 'en_US.UTF-8' } });
    const r = fs.readFileSync(out, 'utf8').trim().split('\n').slice(1).map(l => l.split(',').map(v => (v === 'NA' ? null : Number(v))));
    assert.equal(r.length, viewer.rows.length, 'bucket count');
    viewer.rows.forEach((v, i) => {
      assert.equal(Date.parse(`${String(v[0]).replace(' ', 'T')}Z`), r[i][0], `bucket ${i}: x`);
      assert.equal(num(v[2]), r[i][2], `bucket ${i}: min`);
      assert.equal(num(v[3]), r[i][3], `bucket ${i}: max`);
      if (r[i][1] === null) assert.equal(v[1], null);
      else assert.ok(Math.abs(num(v[1])! - r[i][1]!) <= 1e-9 * Math.max(1, Math.abs(r[i][1]!)), `bucket ${i}: mean ${v[1]} vs ${r[i][1]}`); // documented: last bits may differ
    });
  } finally { await doc.close(); fs.rmSync(dir, { recursive: true, force: true }); }
});
