import assert from 'node:assert/strict';
import test from 'node:test';
import { resultToLatex } from '../src/latexTable';
import { capturedRange } from '../src/queryRange';
import { validateQueryMessage } from '../src/queryMessages';

test('LaTeX table preserves grid display, exact numbers, Unicode and NULL', () => {
  assert.equal(resultToLatex(['TARİH', 'Value'], [['İstanbul', '12345678901234567890.125'], [null, 0]], ['other', 'numeric']),
    '\\begin{table}\n\\centering\n\\begin{tabular}{lr}\n\\hline\nTARİH & Value \\\\\n\\hline\nİstanbul & 12,345,678,901,234,567,890.125 \\\\\nNULL & 0 \\\\\n\\hline\n\\end{tabular}\n\\end{table}\n');
});
test('every LaTeX special is escaped once; controls and bidi do not survive', () => {
  const result = resultToLatex(['\\&%$#_{}~^'], [['a\r\nb\t\x00\x7f\x85\u202eb\u2066İ']], ['other']);
  assert.ok(result.includes('\\textbackslash{}\\&\\%\\$\\#\\_\\{\\}\\textasciitilde{}\\textasciicircum{}'));
  assert.ok(result.includes('a b     b İ'));
  assert.doesNotMatch(result, /[\u0000-\u0009\u000b-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/);
});
test('empty results keep the header; limits refuse without a partial table', () => {
  assert.match(resultToLatex(['Header'], [], ['other']), /Header \\\\/);
  assert.doesNotThrow(() => resultToLatex(['x'], Array.from({ length: 500 }, () => [1]), ['numeric']));
  assert.throws(() => resultToLatex(['x'], Array.from({ length: 501 }, () => [1]), ['numeric']), /501 rows/);
  assert.throws(() => resultToLatex(Array(31).fill('x'), [], Array(31).fill('other')), /31 columns/);
  assert.throws(() => resultToLatex(['x'], [[1]], ['numeric'], true), /capped at 1 rows/);
  assert.throws(() => resultToLatex(['x'], [[]], ['numeric']), /incomplete/);
});
test('copy requests require a current integer result token, never rows from the webview', () => {
  assert.doesNotThrow(() => validateQueryMessage({ command: 'copyResultLatex', token: 1 }));
  for (const token of [undefined, 0, -1, NaN, '1', 1.5])
    assert.throws(() => validateQueryMessage({ command: 'copyResultLatex', token }));
});

test('Copy as LaTeX takes the result range from the captured rows, without an ORDER BY', () => {
  const rows = Array.from({ length: 100 }, (_, r) => Array.from({ length: 40 }, (_, c) => r * 100 + c));
  const snapshot = { context: { token: 1, label: '', rows: 100, columns: 40 }, sql: 'SELECT * FROM t LIMIT 100',
    result: { columns: rows[0].map((_, c) => `c${c}`), rows, columnStatsKind: rows[0].map((_, c) => (c ? 'numeric' : 'other')), truncated: true } } as never;
  assert.deepEqual(capturedRange(snapshot, 'a2:C3'), { columns: ['c0', 'c1', 'c2'], rows: [[100, 101, 102], [200, 201, 202]], columnStatsKind: ['other', 'numeric', 'numeric'] });
  // A worksheet's headers are a row of the sheet: taken from the table, inside the range or not, and never twice.
  const sheet = { ...(snapshot as any), worksheet: 'S' };
  const table = { top: 2, bottom: 50, left: 1, right: 4, headerRow: 2, columns: ['Date', 'x', 'y'], columnStatsKind: ['datetime', 'numeric', 'numeric'] } as never;
  assert.deepEqual(capturedRange(sheet, 'B10:C11', [table]), { columns: ['Date', 'x'], rows: [[901, 902], [1001, 1002]], columnStatsKind: ['datetime', 'numeric'] });
  assert.deepEqual(capturedRange(sheet, 'C3:D4', [table]), { columns: ['x', 'y'], rows: [[302, 303]], columnStatsKind: ['numeric', 'numeric'] });
  assert.deepEqual(capturedRange(sheet, 'A10:B10', [table]).columns, ['c0', 'c1'], 'wider than the table: the sheet columns');
  assert.throws(() => capturedRange(snapshot, 'A1:C101'), /exceeds/);
  assert.throws(() => capturedRange(snapshot, 'A1:AO2'), /exceeds/);
  assert.throws(() => capturedRange(snapshot, 'C3:A1'), /reversed/);
  assert.doesNotThrow(() => validateQueryMessage({ command: 'copyResultLatex', token: 1, range: 'A1:C3' }));
  assert.throws(() => validateQueryMessage({ command: 'copyResultLatex', token: 1, range: 5 }));
});
