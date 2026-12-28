import test from 'node:test';
import assert from 'node:assert/strict';
import * as fs from 'node:fs';

// The webview script has no exports, so its one pure function is read out of the file.
const source = fs.readFileSync('media/pdf-vscode/privacy.js', 'utf8');
const middle = new Function(`${/  function middle[\s\S]*?\n  }\n/.exec(source)![0]} return middle;`)() as
  (rect: number[], chars: object[], range: [number, number]) => number[];
const line = (y0: number, y1: number) => ({ x0: 0, x1: 50, y0, y1 });

test('a redacted selection keeps clear of the lines above and below', () => {
  const rect = [0, 100, 50, 120];
  assert.deepEqual(middle(rect, [line(100, 120)], [0, 0]), [0, 103, 50, 117], 'a line on its own');
  assert.deepEqual(middle(rect, [line(84, 104), line(100, 120), line(116, 136)], [1, 1]), [0, 103.5, 50, 116.5], 'tight lines');
  const [, top, , bottom] = middle(rect, [line(89, 109), line(100, 120), line(111, 131)], [1, 1]);
  assert.ok(Math.abs(top - 100 - 20 / 3) < 1e-9 && Math.abs(120 - 20 / 3 - bottom) < 1e-9, 'never more than a third');
  assert.deepEqual(middle(rect, [line(84, 104), line(100, 120)], [0, 1]), [0, 103, 50, 117], 'selected lines are not neighbours');
});
