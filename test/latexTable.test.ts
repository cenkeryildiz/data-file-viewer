import assert from 'node:assert/strict';
import test from 'node:test';
import { resultToLatex } from '../src/latexTable';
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
