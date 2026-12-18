// PDF-PREVIEW-01: a page bitmap within 1% of its box is drawn 1:1 on device pixels; a stale one keeps filling the box.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const source = fs.readFileSync(path.join(__dirname, '../media/pdf/web/static/viewer.js'), 'utf8');
const start = source.indexOf('function snapBitmap(wrap, p)');
assert.ok(start > 0, 'snapBitmap is in viewer.js');
const body = source.slice(start, source.indexOf('\n}\n', start) + 2);
const make = (dpr, zoom) => new Function('S', 'cssWidth', 'cssHeight', `${body}; return snapBitmap;`)(
  { dpr }, p => (p.width / 72) * 96 * zoom, p => (p.height / 72) * 96 * zoom);
const page = { width: 595.276, height: 841.89 };
const wrapWith = img => ({ querySelector: () => img });
const image = (naturalWidth, naturalHeight) => ({ naturalWidth, naturalHeight, style: { width: '', height: '' } });

test('a bitmap a pixel or two off the box is drawn at its own pixel size / DPR', () => {
  const img = image(1034, 1462);                       // 125 dpi; the box is 1035.2 x 1463.9 device px at zoom 0.652
  make(2, 0.652)(wrapWith(img), page);
  assert.deepEqual([img.style.width, img.style.height], ['517px', '731px']);
});

test('a stale bitmap (zoom changed) is released to fill the box again', () => {
  const img = image(1034, 1462);
  img.style.width = '517px'; img.style.height = '731px';
  make(2, 0.815)(wrapWith(img), page);                 // zoom stepped by 1.25
  assert.deepEqual([img.style.width, img.style.height], ['', '']);
});

test('a soft base under tiles, and an image not yet decoded, are left alone', () => {
  const base = image(300, 424);
  make(2, 0.652)(wrapWith(base), page);
  assert.deepEqual([base.style.width, base.style.height], ['', '']);
  const none = image(0, 0);
  make(2, 0.652)(wrapWith(none), page);
  assert.deepEqual([none.style.width, none.style.height], ['', '']);
  assert.doesNotThrow(() => make(2, 1)(wrapWith(null), page));
});
