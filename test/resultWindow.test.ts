// G1: windowed result grid. Pure parts always run; the native part needs a real table worker (DFV_TABLE_WORKER).
import test from 'node:test';
import assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as os from 'node:os';
import * as path from 'node:path';
import { KEPT_WINDOWS, WINDOW_ROWS, WindowTracker, sparseRows, windowsFor } from '../src/resultWindow';
import { computeDisplayOrder } from '../src/gridOrder';
import { MAX_SCROLL_PX, computeVirtualWindow } from '../src/virtualWindow';
import { validateQueryMessage } from '../src/queryMessages';
import { NativeDocument } from '../src/backend/nativeDocument';

const page = (offset: number, n = WINDOW_ROWS) => Array.from({ length: n }, (_, i) => [offset + i]);

test('sparse rows keep the full length and only the first window', () => {
  const rows = sparseRows(page(0), 250_000);
  assert.equal(rows.length, 250_000);
  assert.deepEqual(rows[999], [999]);
  assert.equal(rows[1000], undefined);
  assert.equal(Object.keys(rows).length, WINDOW_ROWS);
});

test('window indices cover a visible span exactly', () => {
  assert.deepEqual(windowsFor(0, 40), [0]);
  assert.deepEqual(windowsFor(990, 1010), [0, 1]);
  assert.deepEqual(windowsFor(2000, 3000), [2]);
});

test('tracker prioritizes the current viewport without queueing obsolete reads; failed pages can retry', () => {
  const rows = sparseRows(page(0), 2500);
  const t = new WindowTracker(7, rows);
  assert.deepEqual(t.request(0, 40), []);
  assert.deepEqual(t.request(1990, 2040), [1]);
  assert.deepEqual(t.request(2000, 2040), [], 'only one page may be in flight');
  assert.equal(t.fill(3000, page(3000), 2000), false, 'never requested');
  assert.equal(t.fill(1000, page(1000, 10), 2000), false, 'wrong size');
  assert.equal(t.hasFailed(1990, 2000), true);
  assert.deepEqual(t.request(2000, 2040), [2], 'scrolling on to another page still works');
  assert.equal(t.fail(2000), true);
  assert.deepEqual(t.request(2000, 2040), [], 'no automatic error loop');
  t.retryFailed();
  assert.deepEqual(t.request(2000, 2040), [2]);
  assert.equal(t.fill(2000, page(2000, 500), 2000), true, 'last window is short');
  assert.deepEqual(rows[2499], [2499]);
  assert.equal(t.fill(2000, page(2000, 500), 2000), false, 'a duplicate reply is dropped');
  assert.deepEqual(t.request(1000, 1040), [1]);
});

test('webview keeps at most KEPT_WINDOWS windows, dropping the farthest', () => {
  const total = (KEPT_WINDOWS + 5) * WINDOW_ROWS;
  const rows = sparseRows(page(0), total);
  const t = new WindowTracker(1, rows);
  for (let w = 1; w < KEPT_WINDOWS + 5; w++) {
    assert.deepEqual(t.request(w * WINDOW_ROWS, w * WINDOW_ROWS + 10), [w]);
    assert.ok(t.fill(w * WINDOW_ROWS, page(w * WINDOW_ROWS), w * WINDOW_ROWS));
  }
  assert.equal(Object.keys(rows).length, KEPT_WINDOWS * WINDOW_ROWS);
  assert.equal(rows[0], undefined, 'the farthest window was dropped');
  assert.ok(rows[total - 1], 'the visible window stays');
  assert.deepEqual(t.request(0, 10), [0], 'a dropped window is requested again');
});

test('a windowed result is never sorted client-side', () => {
  const rows = sparseRows([[3], [1], [2]], 200_000);
  const order = computeDisplayOrder({ rows, columnStatsKind: ['numeric'], windowed: { token: 1, rows: 200_000 } }, { columnIndex: 0, direction: 'asc' });
  assert.equal(order.length, 200_000);
  assert.deepEqual(order.slice(0, 3), [0, 1, 2]);
});

test('a result taller than the browser allows scrolls proportionally, end to end', () => {
  const rowCount = 50_000_000, rowHeight = 25, viewportHeight = 400;
  const at = (scrollTop: number) => computeVirtualWindow({ scrollTop, viewportHeight, rowHeight, rowCount });
  for (const scrollTop of [0, 1, 199, 12_345, MAX_SCROLL_PX / 2, MAX_SCROLL_PX - viewportHeight]) {
    const w = at(scrollTop);
    assert.ok(w.topSpacerPx >= 0 && w.bottomSpacerPx >= 0 && w.start <= w.end && w.end <= rowCount);
    assert.ok(w.topSpacerPx <= scrollTop, 'rows start at or above the viewport');
    assert.ok(w.topSpacerPx + (w.end - w.start) * rowHeight >= scrollTop + viewportHeight || w.end === rowCount, 'viewport is covered');
    assert.ok(Math.abs(w.topSpacerPx + (w.end - w.start) * rowHeight + w.bottomSpacerPx - MAX_SCROLL_PX) <= viewportHeight + rowHeight, 'height stays at the cap');
  }
  assert.equal(at(0).start, 0);
  assert.equal(at(MAX_SCROLL_PX - viewportHeight).end, rowCount, 'the last row is reachable');
  // Below the cap nothing changes.
  assert.deepEqual(computeVirtualWindow({ scrollTop: 5000, viewportHeight, rowHeight, rowCount: 1000 }).start, 192);
});

test('window requests are validated before reaching the host', () => {
  validateQueryMessage({ command: 'resultWindow', token: 1, offset: 5000 });
  validateQueryMessage({ command: 'resultWindow', token: 1, offset: 100_000_000 });
  for (const bad of [{ token: 0, offset: 0 }, { token: 1, offset: 1500 }, { token: 1, offset: -1000 }, { token: 1, offset: 4_295_000_000 }, { token: 1 }]) {
    assert.throws(() => validateQueryMessage({ command: 'resultWindow', ...bad }), /Invalid or oversized/);
  }
});

const worker = process.env.DFV_TABLE_WORKER;
test('native: a result above 100,000 rows stays in the worker (temp table) and reads by window', { skip: !worker, timeout: 120000 }, async () => {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'dfv-g1-')));
  const csv = path.join(dir, 'rows150000.csv');
  const lines = ['id,label']; for (let i = 0; i < 150_000; i++) lines.push(`${i},r${i}`);
  fs.writeFileSync(csv, lines.join('\n') + '\n');
  const before = fs.readFileSync(csv);
  const doc = await NativeDocument.open({ executable: worker!, env: { TMPDIR: dir, DFV_TABLE_STATE_DIR: path.join(dir, 'state') } }, csv);
  try {
    const [table] = await doc.listTables();
    const sql = `select id, label from "${table.replace(/"/g, '""')}" order by id`;
    const held = await doc.runQueryWindowed(sql);
    assert.ok(held.window, 'held');
    assert.equal(held.window.rows, 150_000);
    assert.equal(held.rows.length, WINDOW_ROWS);
    const last = await doc.readResultWindow(held.window, 149_000);
    assert.equal(last.length, WINDOW_ROWS);
    assert.deepEqual(last.at(-1)!.map(String), ['149999', 'r149999']);
    await assert.rejects(doc.readResultWindow(held.window, 150_000));
    await doc.releaseResultWindow(held.window);
    await assert.rejects(doc.readResultWindow(held.window, 0), 'a released handle reads nothing');
    // At or below the threshold nothing is held and every row arrives, as before.
    const small = await doc.runQueryWindowed(`${sql} limit 100000`);
    assert.equal(small.window, undefined);
    assert.equal(small.rows.length, 100_000);
    const sorted = await doc.runSortedQueryWindowed(sql, 'id', 'desc');
    assert.ok(sorted.window);
    assert.deepEqual(sorted.rows[0].map(String), ['149999', 'r149999']);
    await doc.releaseResultWindow(sorted.window);
  } finally {
    await doc.close();
    assert.deepEqual(fs.readFileSync(csv), before, 'source unchanged');
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
