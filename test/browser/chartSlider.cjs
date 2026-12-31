// The slider under a zoomed chart, and the wheel zoom. Uses installed Chrome.
// node test/browser/chartSlider.cjs [page.html written by the R helpers' .ec_page()]
const { chromium } = require('playwright');
const esbuild = require('esbuild');
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');

const near = (a, b, tolerance, what) => assert.ok(Math.abs(a - b) <= tolerance, `${what}: ${a} is not ${b}`);

/** The checks the viewer and the R page share. `view` returns the window in percent. */
async function gestures(page, sliderSelector, canvasSelector, view, shots) {
  const slider = page.locator(sliderSelector);
  assert.equal(await slider.isVisible(), false, 'no slider while the whole series is on screen');
  const plot = await page.locator(canvasSelector).first().boundingBox();
  const cx = plot.x + plot.width / 2, cy = plot.y + plot.height / 2;
  await page.mouse.move(cx, cy);
  // A trackpad swipe: 40 small events. ECharts' own step made this 1.1^40 = 45 times.
  for (let i = 0; i < 40; i++) await page.mouse.wheel(0, -10);
  await page.waitForTimeout(200);
  let [a, b] = await view();
  near(100 / (b - a), Math.exp(0.4), 0.02, 'zoom of a swipe');
  assert.equal(await slider.isVisible(), true);
  const after = await page.locator(canvasSelector).first().boundingBox();
  assert.deepEqual(after, plot, 'the plot does not move when the slider appears');

  // Drag across the plot; one below the floor does nothing.
  const drag = async (x0, x1, y) => { await page.mouse.move(x0, y); await page.mouse.down(); await page.mouse.move(x1, y, { steps: 8 }); await page.mouse.up(); await page.waitForTimeout(250); };
  const before = await view();
  await drag(cx, cx + 9, cy);
  assert.deepEqual(await view(), before, 'a 9 px drag is a click');
  await drag(cx - 60, cx + 60, cy);
  [a, b] = await view();
  assert.ok(b - a < 15, `drag zooms: ${b - a}`);

  // The slider keeps the zoom.
  const span = b - a, box = await slider.boundingBox(), y = box.y + box.height / 2;
  assert.ok(box.width > plot.width * 0.8, 'the slider spans the plot');
  const thumb = Math.max(24, box.width * span / 100);
  const at = (from) => box.x + from / (100 - span) * (box.width - thumb) + thumb / 2;
  await page.mouse.move(at(a), y); await page.mouse.down();
  await page.mouse.move(at(a) + 120, y, { steps: 10 });
  let [c, d] = await view();
  near(d - c, span, 1e-6, 'zoom kept while moving right');
  near(c - a, 120 / (box.width - thumb) * (100 - span), 0.5, 'distance moved');
  if (shots) await page.screenshot({ path: shots });
  await page.mouse.move(box.x - 50, y, { steps: 10 }); await page.mouse.up();
  [c, d] = await view();
  near(c, 0, 1e-6, 'left end'); near(d - c, span, 1e-6, 'zoom kept at the left end');
  await page.keyboard.press('End');
  [c, d] = await view();
  near(d, 100, 1e-6, 'right end'); near(d - c, span, 1e-6, 'zoom kept at the right end');
  await page.waitForTimeout(100);
}

(async () => {
  const bundle = await esbuild.build({
    stdin: { contents: fs.readFileSync('src/chartView.ts', 'utf8') + '\nexport function testChart() { return chart; }', resolveDir: path.resolve('src'), loader: 'ts' },
    bundle: true, write: false, format: 'iife', globalName: 'viewerTest', platform: 'browser',
  });
  const browser = await chromium.launch({ channel: process.env.CI ? undefined : 'chrome', headless: true });
  try {
    const shotDir = process.env.DFV_SHOTS;
    const page = await browser.newPage({ viewport: { width: 1000, height: 640 } });
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.stack || String(error)));
    await page.setContent('<body style="margin:0"><div id="chart-root" class="chart-root"></div>');
    await page.addStyleTag({ path: 'media/main.css' });
    await page.evaluate(() => { window.sent = []; window.acquireVsCodeApi = () => ({ postMessage: (m) => window.sent.push(m) }); });
    await page.addScriptTag({ content: bundle.outputFiles[0].text });
    const view = () => page.evaluate(() => viewerTest.testChart().getModel().getComponent('dataZoom').getPercentRange());
    const show = async (message) => { await page.evaluate((m) => window.postMessage(m, '*'), message); await page.waitForTimeout(200); };
    const day = 86400000, t0 = Date.UTC(2010, 0, 1);
    const iso = (i) => new Date(t0 + i * day).toISOString();

    // Dates with a long hole in the middle: the slider moves across it.
    const rows = Array.from({ length: 3000 }, (_, i) => i).filter((i) => i < 500 || i > 900).map((i) => [iso(i), Math.sin(i / 90) + i / 900, Math.cos(i / 60)]);
    await show({ command: 'chart', xColumn: 'd', yColumns: ['a', 'b'], columns: ['d', 'a', 'b'], rows, xAxisMode: 'time', truncated: false, maxPoints: 200000 });
    await gestures(page, '.chart-slider', '.chart-canvas canvas', view, shotDir && path.join(shotDir, 'viewer.png'));
    await page.locator('.chart-slider').evaluate((el) => { el.value = String(20); el.dispatchEvent(new Event('input')); });
    near((await view())[0], 20, 1e-6, 'inside the hole');
    await page.locator('.chart-reset').click();
    assert.equal(await page.locator('.chart-slider').isVisible(), false, 'reset hides the slider');
    assert.deepEqual(await page.evaluate(() => window.sent.filter((m) => m.command === 'chartZoom')), [], 'an exact chart never re-reads');

    // Names on the axis: small steps are not lost to rounding.
    await show({ command: 'chart', xColumn: 'n', yColumns: ['a'], columns: ['n', 'a'], rows: Array.from({ length: 50 }, (_, i) => ['r' + i, i % 9]), xAxisMode: 'category', truncated: false, maxPoints: 200000 });
    await gestures(page, '.chart-slider', '.chart-canvas canvas', view);

    // A reduced chart holds only the range it re-read. Moving off it draws the overview, then re-reads.
    const n = 2000, reduced = Array.from({ length: n }, (_, i) => [iso(i), i, i - 1, i + 1]);
    await show({ command: 'chart', xColumn: 'd', yColumns: ['a'], columns: ['d', 'mean', 'min', 'max'], rows: reduced, xAxisMode: 'time', truncated: false, maxPoints: 5000, reducedFrom: 400000 });
    const asked = () => page.evaluate(() => window.sent.filter((m) => m.command === 'chartZoom').at(-1));
    const drawn = () => page.evaluate(() => { const s = viewerTest.testChart().getOption().series; return { series: s.length, points: s[0].data.length }; });
    await page.evaluate(() => viewerTest.testChart().dispatchAction({ type: 'dataZoom', start: 20, end: 30 }));
    await page.waitForTimeout(350);
    const first = await asked();
    await show({ command: 'chartRange', seq: first.seq, columns: ['d', 'a'], rows: Array.from({ length: 190 }, (_, i) => [iso(405 + i), i]), truncated: false });
    assert.deepEqual(await drawn(), { series: 1, points: 190 }, 'exact points');
    await page.locator('.chart-slider').evaluate((el) => { el.value = String(60); el.dispatchEvent(new Event('input')); });
    assert.deepEqual(await drawn(), { series: 3, points: n }, 'the overview while moving');
    near((await view())[0], 60, 1e-6, 'moved off the re-read range');
    await page.waitForTimeout(350);
    const second = await asked();
    assert.ok(second.seq > first.seq && second.range[0] > first.range[1], 'the new range is re-read');
    near(second.range[1] - second.range[0], first.range[1] - first.range[0], 1000, 'same width');
    await show({ command: 'chartRange', seq: second.seq, columns: ['d', 'a'], rows: [], truncated: false });
    await page.locator('.chart-slider').evaluate((el) => { el.value = String(20); el.dispatchEvent(new Event('input')); });
    assert.equal((await drawn()).points, n, 'a range without points can be left again');
    await show({ command: 'chartError', message: 'x' });
    assert.equal(await page.locator('.chart-slider').isVisible(), false, 'no slider without a chart');
    assert.deepEqual(errors, []);

    if (process.argv[2]) {
      const r = await browser.newPage({ viewport: { width: 1000, height: 640 } });
      r.on('pageerror', (error) => errors.push(error.stack || String(error)));
      await r.goto('file://' + path.resolve(process.argv[2]));
      await r.waitForTimeout(300);
      const rView = () => r.evaluate(() => echarts.getInstanceByDom(document.getElementById('ec-chart')).getModel().getComponent('dataZoom').getPercentRange());
      await gestures(r, '.ec-slider', '#ec-chart canvas', rView, shotDir && path.join(shotDir, 'r.png'));
      await r.locator('.ec-reset-zoom-btn').click();
      assert.equal(await r.locator('.ec-slider').isVisible(), false);
      assert.equal(await r.evaluate(() => document.documentElement.scrollHeight <= innerHeight), true, 'the page does not scroll');
      assert.deepEqual(errors, []);
      console.log('R page passed');
    }
    console.log('chart slider passed');
  } finally { await browser.close(); }
})().catch((error) => { console.error(error); process.exitCode = 1; });
