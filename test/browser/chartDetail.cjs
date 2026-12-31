// Uses installed Chrome. From the repository root:
// npm ci && node test/browser/chartDetail.cjs
const { chromium } = require('playwright');
const esbuild = require('esbuild');
const fs = require('node:fs');
const assert = require('node:assert/strict');
(async () => {
  const bundle = await esbuild.build({
    stdin: { contents: fs.readFileSync('src/chartView.ts', 'utf8') + '\nexport function testChart() { return chart; }\nexport * from "./chartSpec";', resolveDir: require('node:path').resolve('src'), loader: 'ts' },
    bundle: true, write: false, format: 'iife', globalName: 'viewerTest', platform: 'browser',
  });
  const browser = await chromium.launch({ channel: process.env.CI ? undefined : 'chrome', headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 1000, height: 700 } });
    const errors = [];
    page.on('pageerror', error => errors.push(error.stack || String(error)));
    await page.setContent('<style>.chart-canvas{width:950px;height:550px}</style><div id="chart-root"></div>');
    await page.evaluate(() => { window.acquireVsCodeApi = () => ({ postMessage() {} }); });
    await page.addScriptTag({ content: bundle.outputFiles[0].text });
    const result = await page.evaluate(async () => {
      const pause = () => new Promise(resolve => setTimeout(resolve, 60));
      const start = Date.UTC(2020, 0, 1);
      const rows = Array.from({ length: 200000 }, (_, i) => [new Date(start + i * 1000).toISOString(), i === 100 ? 1.23456789012345 : i % 100]);
      window.postMessage({ command: 'chart', xColumn: 'time', yColumns: ['value'], columns: ['time', 'value'], rows, xAxisMode: 'time', truncated: false, maxPoints: 200000 }, '*');
      await pause();
      const chart = viewerTest.testChart();
      const state = () => {
        const option = chart.getOption();
        return { tooltip: option.tooltip[0].showContent, symbols: option.series[0].showSymbol, large: option.series[0].large, type: option.series[0].type };
      };
      const inspectCross = async () => {
        const labelsBefore = chart.getZr().storage.getDisplayList().filter(el => el.type === 'tspan').length;
        chart.dispatchAction({ type: 'updateAxisPointer', x: 413, y: 213 });
        await pause();
        chart.getZr().flush();
        const display = chart.getZr().storage.getDisplayList(true);
        const lines = display.filter(el => el.type.toLowerCase() === 'line').map(el => el.shape);
        const option = chart.getOption().tooltip[0];
        return {
          vertical: lines.some(s => Math.abs(s.x1 - 413) <= 1 && s.x1 === s.x2 && Math.abs(s.y2 - s.y1) > 100),
          horizontal: lines.some(s => Math.abs(s.y1 - 213) <= 1 && s.y1 === s.y2 && Math.abs(s.x2 - s.x1) > 100),
          extraLabels: display.filter(el => el.type === 'tspan').length - labelsBefore,
          popup: option.showContent,
          trigger: option.trigger,
        };
      };
      const initial = state();
      const denseCross = await inspectCross();
      chart.dispatchAction({ type: 'dataZoom', startValue: start, endValue: start + 2999 * 1000 });
      await pause();
      const boundary = state();
      const renderedSymbols = chart.getZr().storage.getDisplayList().filter(el => el.type === 'path').length;
      chart.dispatchAction({ type: 'showTip', seriesIndex: 0, dataIndex: 100 });
      await pause();
      const text = document.body.textContent;
      const readoutEl = document.querySelector('.chart-readout');
      const readout = { shown: !readoutEl.hidden, text: readoutEl.textContent };
      chart.dispatchAction({ type: 'dataZoom', startValue: start, endValue: start + 3000 * 1000 });
      await pause();
      const over = state();
      chart.dispatchAction({ type: 'dataZoom', batch: [{ start: 50, end: 50.1 }] });
      await pause();
      const wheel = state();
      document.querySelector('.chart-mode').click();
      await pause();
      const scatter = state();
      document.querySelector('.chart-reset').click();
      await pause();
      const reset = state();
      const resetCross = await inspectCross();
      document.querySelector('.chart-mode').click();
      await pause();
      const lineReset = state();
      // Category axes, gaps and hidden series share the same detail gate.
      window.postMessage({ command: 'chart', xColumn: 'label', yColumns: ['a', 'b'], columns: ['label', 'a', 'b'], rows: Array.from({ length: 4000 }, (_, i) => ['row' + i, i, i < 2000 ? null : i]), xAxisMode: 'category', truncated: false, maxPoints: 200000 }, '*');
      await pause();
      const categoryChart = viewerTest.testChart();
      categoryChart.dispatchAction({ type: 'dataZoom', startValue: 0, endValue: 1999 });
      await pause();
      const category = categoryChart.getOption().tooltip[0].showContent;
      categoryChart.dispatchAction({ type: 'dataZoom', start: 0, end: 100 });
      categoryChart.dispatchAction({ type: 'legendUnSelect', name: 'a' });
      // legendUnSelect emits legendunselected, whereas a click emits legendselectchanged.
      categoryChart.dispatchAction({ type: 'legendToggleSelect', name: 'a' });
      categoryChart.dispatchAction({ type: 'legendToggleSelect', name: 'a' });
      await pause();
      const hidden = categoryChart.getOption().tooltip[0].showContent;
      return { readout, initial, boundary, over, wheel, scatter, reset, lineReset, renderedSymbols, text, category, hidden, denseCross, resetCross };
    });
    for (const cross of [result.denseCross, result.resetCross]) {
      assert.equal(cross.vertical, true, JSON.stringify(cross));
      assert.equal(cross.horizontal, true, JSON.stringify(cross));
      assert.equal(cross.extraLabels, 0);
      assert.equal(cross.popup, false);
      assert.equal(cross.trigger, 'none');
    }
    assert.equal(result.initial.tooltip, false);
    assert.equal(result.initial.symbols, false);
    assert.equal(result.boundary.tooltip, true);
    assert.equal(result.boundary.symbols, true);
    assert.ok(result.renderedSymbols >= 3000, JSON.stringify(result));
    // Popup and corner readout: the date once, and a rounded value.
    assert.equal(result.readout.shown, true);
    assert.equal(result.readout.text.trim(), '1 Jan 2020 00:01:40 value: 1.235');
    assert.ok(!result.text.includes('1.2345') && !result.text.includes('T00:01:40'), 'no exact value or raw timestamp');
    assert.ok(result.text.replace(result.readout.text, '').includes('1.235'), 'the popup shows it too');
    assert.equal(result.over.tooltip, false);
    assert.equal(result.wheel.tooltip, true);
    assert.equal(result.scatter.type, 'scatter');
    assert.equal(result.scatter.large, false);
    assert.equal(result.reset.tooltip, false);
    assert.equal(result.reset.large, true);
    assert.equal(result.lineReset.symbols, false);
    assert.equal(result.category, true);
    assert.equal(result.hidden, true);
    const drag = await page.evaluate(() => {
      const chart = viewerTest.testChart();
      chart.dispatchAction({ type: 'legendToggleSelect', name: 'a' });
      chart.dispatchAction({ type: 'dataZoom', start: 0, end: 100 });
      const rect = document.querySelector('.chart-canvas').getBoundingClientRect();
      return [500, 700].map(x => {
        const point = chart.convertToPixel({ gridIndex: 0 }, [x, 1000]);
        return { x: rect.left + point[0], y: rect.top + point[1] };
      });
    });
    await page.mouse.move(drag[0].x, drag[0].y);
    await page.mouse.down();
    await page.mouse.move(drag[1].x, drag[1].y, { steps: 10 });
    await page.mouse.up();
    await page.waitForTimeout(150);
    assert.equal(await page.evaluate(() => viewerTest.testChart().getOption().tooltip[0].showContent), true);
    await page.locator('.chart-reset').click();
    assert.equal(await page.evaluate(() => viewerTest.testChart().getOption().tooltip[0].showContent), false);
    const box = await page.locator('.chart-canvas').boundingBox();
    await page.mouse.move(box.x + 413, box.y + 213);
    await page.waitForTimeout(100);
    const mouseCross = await page.evaluate(() => {
      const chart = viewerTest.testChart();
      const lines = chart.getZr().storage.getDisplayList(true)
        .filter(el => el.type.toLowerCase() === 'line').map(el => el.shape);
      const popups = [...document.querySelectorAll('div')].filter(el =>
        el.style.position === 'absolute' && el.textContent.includes('row') &&
        getComputedStyle(el).visibility !== 'hidden' && getComputedStyle(el).display !== 'none');
      return {
        vertical: lines.some(s => Math.abs(s.x1 - 413) <= 1 && s.x1 === s.x2 && Math.abs(s.y2 - s.y1) > 100),
        horizontal: lines.some(s => Math.abs(s.y1 - 213) <= 1 && s.y1 === s.y2 && Math.abs(s.x2 - s.x1) > 100),
        popups: popups.length,
        emphasis: chart.getOption().axisPointer[0].triggerEmphasis,
      };
    });
    assert.deepEqual(mouseCross, { vertical: true, horizontal: true, popups: 0, emphasis: false });

    // PLOT-01: R-reference styling, theme, zoom/reset, hover and escaping on the live chart.
    await page.addStyleTag({ path: 'media/main.css' });
    await page.emulateMedia({ colorScheme: 'dark' });
    await page.evaluate(() => {
      document.body.style.background = '#1e1e1e';
      document.getElementById('chart-root').className = 'chart-root';
    });
    const r = await page.evaluate(async () => {
      const pause = () => new Promise(resolve => setTimeout(resolve, 80));
      const day = 86400000, t0 = Date.UTC(2010, 0, 1);
      const rows = Array.from({ length: 40 }, (_, i) => [new Date(t0 + i * day).toISOString(), i === 3 ? null : i * 0.25 - 2, 10 + (i % 7)]);
      window.postMessage({ command: 'chart', xColumn: 'd', yColumns: ['a', 'b'], columns: ['d', 'a', 'b'], rows, xAxisMode: 'time', truncated: false, maxPoints: 1000 }, '*');
      await pause();
      const two = viewerTest.testChart();
      const t = two.getOption();
      const all = rows.flatMap(r => [r[1], r[2]]).filter(v => v !== null);
      const ext = viewerTest.finiteExtent(all);
      const want = viewerTest.padValueRange(ext);
      const wantTicks = viewerTest.evenBreaks(ext.lo, ext.hi, 8);
      const xwant = viewerTest.padTimeRange(viewerTest.finiteExtent(rows.map(r => Date.parse(r[0]))));
      const detail = {
        series: t.series.map(s => ({ colour: s.lineStyle.color, width: s.lineStyle.width, symbol: s.showSymbol, connect: s.connectNulls, dash: s.lineStyle.type })),
        y: { min: t.yAxis[0].min, max: t.yAxis[0].max, ticks: t.yAxis[0].axisLabel.customValues, want, wantTicks },
        x: { min: t.xAxis[0].min, max: t.xAxis[0].max, want: xwant },
        chrome: {
          background: t.backgroundColor,
          axisFont: [t.yAxis[0].axisLabel.fontFamily, t.yAxis[0].axisLabel.fontSize],
          frame: [t.grid[0].show, t.grid[0].borderWidth, t.grid[0].borderColor, t.yAxis[0].axisLine.show, t.xAxis[0].axisLine.onZero],
          split: [t.yAxis[0].splitLine.lineStyle.color, t.yAxis[0].splitLine.lineStyle.width],
          legend: [t.legend[0].textStyle.fontSize, t.legend[0].bottom],
          grid: [t.grid[0].left, t.grid[0].right, t.grid[0].containLabel],
          tooltip: [t.tooltip[0].transitionDuration, t.tooltip[0].borderColor, t.tooltip[0].textStyle.fontSize, t.tooltip[0].axisPointer.snap, t.tooltip[0].axisPointer.crossStyle.color],
          zoomType: t.dataZoom.map(z => z.type), brush: t.brush[0].brushType,
        },
        rootBackground: getComputedStyle(document.getElementById('chart-root')).backgroundColor,
        titleFont: getComputedStyle(document.querySelector('.chart-title')).fontFamily + '|' + getComputedStyle(document.querySelector('.chart-title')).fontWeight,
      };
      // Hover: the detail popup shows exact values and escapes a hostile series name.
      window.postMessage({ command: 'chart', xColumn: 'd', yColumns: ['<img src=x onerror=window.__pwned=1>'], columns: ['d', '<img src=x onerror=window.__pwned=1>'], rows: rows.map(r => [r[0], r[2]]), xAxisMode: 'time', truncated: false, maxPoints: 1000 }, '*');
      await pause();
      const hostile = viewerTest.testChart();
      hostile.dispatchAction({ type: 'showTip', seriesIndex: 0, dataIndex: 5 });
      await pause();
      document.querySelector('.chart-mode').click(); await pause(); // a lone scatter has no legend either
      detail.hover = { images: document.querySelectorAll('img').length, text: document.body.textContent.includes('<img src=x onerror=window.__pwned=1>'), pwned: window.__pwned === 1, single: hostile.getOption().series[0].itemStyle.color, legend: hostile.getOption().legend[0] };
      return detail;
    });
    assert.deepEqual(r.series.map(s => s.colour), ['#07076c', '#9b2226']);
    assert.deepEqual(r.series.map(s => s.dash), ['solid', [2.8, 2.8]]);
    assert.deepEqual(r.series.map(s => [s.width, s.symbol, s.connect]), [[1.4, true, true], [1.4, true, true]]);
    assert.equal(r.y.min, r.y.want.min); assert.equal(r.y.max, r.y.want.max);
    assert.deepEqual(r.y.ticks, r.y.wantTicks);
    assert.equal(r.y.ticks.length, 8);
    assert.equal(r.x.min, r.x.want.min); assert.equal(r.x.max, r.x.want.max);
    assert.deepEqual(r.chrome, {
      background: '#ffffff', axisFont: ['serif', 11], frame: [true, 1, '#333333', false, false],
      split: ['#e5e5e5', 0.5], legend: [12, 0], grid: [10, 10, true],
      tooltip: [0, '#d0d0d0', 12, true, '#b7b9be'], zoomType: ['inside'], brush: 'lineX',
    });
    // The page stays white and serif under a dark editor theme: the chart is a figure.
    assert.equal(r.rootBackground, 'rgb(255, 255, 255)');
    assert.match(r.titleFont, /serif\|(700|bold)/);
    assert.deepEqual(r.hover.images, 0);
    assert.equal(r.hover.text, true);
    assert.equal(r.hover.pwned, false);
    assert.equal(r.hover.single, '#07076c', 'a lone series takes the first report colour');
    assert.equal(r.hover.legend, undefined, 'a lone series has no legend');

    // The corner readout sits where the data is not: a rising ramp fills bottom-left to top-right, so no point may lie under it.
    await page.evaluate(() => {
      window.postMessage({ command: 'chart', xColumn: 'd', yColumns: ['a'], columns: ['d', 'a'], rows: Array.from({ length: 40 }, (_, i) => [new Date(Date.UTC(2010, 0, 1) + i * 86400000).toISOString(), i]), xAxisMode: 'time', truncated: false, maxPoints: 1000 }, '*');
    });
    await page.waitForTimeout(150);
    const corner = await page.evaluate(async () => {
      const chart = viewerTest.testChart();
      chart.dispatchAction({ type: 'showTip', seriesIndex: 0, dataIndex: 20 });
      await new Promise((r) => setTimeout(r, 100));
      const el = document.querySelector('.chart-readout');
      const box = el.getBoundingClientRect();
      const origin = chart.getDom().getBoundingClientRect();
      const under = Array.from({ length: 40 }, (_, i) => chart.convertToPixel({ gridIndex: 0 }, [Date.UTC(2010, 0, 1) + i * 86400000, i]))
        .filter((p) => origin.left + p[0] >= box.left && origin.left + p[0] <= box.right && origin.top + p[1] >= box.top && origin.top + p[1] <= box.bottom).length;
      return { hidden: el.hidden, under, width: box.width };
    });
    assert.equal(corner.hidden, false);
    assert.ok(corner.width > 0);
    assert.equal(corner.under, 0, 'corner readout covers data points');
    // Zoom/reset with real input: a double-click on the plot resets, one on the legend does not.
    await page.evaluate(() => {
      window.postMessage({ command: 'chart', xColumn: 'd', yColumns: ['a', 'b'], columns: ['d', 'a', 'b'], rows: Array.from({ length: 40 }, (_, i) => [new Date(Date.UTC(2010, 0, 1) + i * 86400000).toISOString(), i, 40 - i]), xAxisMode: 'time', truncated: false, maxPoints: 1000 }, '*');
    });
    await page.waitForTimeout(150);
    const range = () => page.evaluate(() => { const z = viewerTest.testChart().getOption().dataZoom[0]; return [Math.round(z.start), Math.round(z.end)]; });
    const zoomIn = () => page.evaluate(() => viewerTest.testChart().dispatchAction({ type: 'dataZoom', start: 20, end: 60 }));
    const canvasBox = await page.locator('.chart-canvas').boundingBox();
    const inPlot = await page.evaluate(() => { const p = viewerTest.testChart().convertToPixel({ gridIndex: 0 }, [Date.UTC(2010, 0, 20), 20]); return { x: p[0], y: p[1] }; });
    await zoomIn(); await page.waitForTimeout(100);
    assert.deepEqual(await range(), [20, 60]);
    await page.mouse.dblclick(canvasBox.x + canvasBox.width / 2, canvasBox.y + canvasBox.height - 12);
    await page.waitForTimeout(150);
    assert.deepEqual(await range(), [20, 60], 'a double-click on the legend must not reset the zoom');
    await page.mouse.dblclick(canvasBox.x + inPlot.x, canvasBox.y + inPlot.y);
    await page.waitForTimeout(150);
    assert.deepEqual(await range(), [0, 100], 'a double-click inside the plot resets the zoom');
    await zoomIn(); await page.waitForTimeout(100);
    await page.locator('.chart-reset').click();
    await page.waitForTimeout(100);
    assert.deepEqual(await range(), [0, 100]);
    // The y axis follows the zoom once the gesture settles, and the reset brings the first one back.
    const yAxis = () => page.evaluate(() => { const y = viewerTest.testChart().getOption().yAxis[0]; return { min: y.min, max: y.max, ticks: y.axisLabel.customValues, labels: y.axisLabel.customValues.map(v => y.axisLabel.formatter(v)) }; });
    const plot = async (rows, extra = {}) => { await page.evaluate(([rows, extra]) => window.postMessage({ command: 'chart', xColumn: 'd', yColumns: ['a', 'b'], columns: ['d', 'a', 'b'], rows, xAxisMode: 'time', truncated: false, maxPoints: 1000, ...extra }, '*'), [rows, extra]); await page.waitForTimeout(150); };
    const zoomTo = async z => { await page.evaluate(z => viewerTest.testChart().dispatchAction({ type: 'dataZoom', ...z }), z); await page.waitForTimeout(400); };
    const at = i => Date.UTC(2010, 0, 1) + i * 86400000;
    await plot(Array.from({ length: 40 }, (_, i) => [new Date(at(i)).toISOString(), i < 20 ? i * 100 : 1234 + i / 100, i === 5 ? 7000 : 1234.3]));
    const opened = await yAxis();
    await zoomTo({ startValue: at(25), endValue: at(35) });
    const near = await yAxis();
    assert.ok(near.min > 1234.2 && near.min < 1234.25 && near.max > 1234.35 && near.max < 1234.4, JSON.stringify(near));
    assert.equal(new Set(near.labels).size, 8, 'every tick reads differently: ' + near.labels);
    // A series switched off no longer counts, and the drag still zooms after the axis was set.
    await zoomTo({ startValue: at(0), endValue: at(10) });
    assert.ok((await yAxis()).max > 7000);
    await page.evaluate(() => viewerTest.testChart().dispatchAction({ type: 'legendToggleSelect', name: 'b' }));
    await page.waitForTimeout(100);
    assert.ok((await yAxis()).max < 1100);
    const ends = await page.evaluate(x => x.map(v => viewerTest.testChart().convertToPixel({ gridIndex: 0 }, [v, 500])), [at(2), at(6)]);
    await page.mouse.move(canvasBox.x + ends[0][0], canvasBox.y + ends[0][1]); await page.mouse.down();
    await page.mouse.move(canvasBox.x + ends[1][0], canvasBox.y + ends[1][1], { steps: 8 }); await page.mouse.up();
    await page.waitForTimeout(400);
    const dragged = await yAxis();
    assert.ok(dragged.ticks[0] >= 200 && dragged.ticks.at(-1) <= 600, JSON.stringify(dragged));
    await page.locator('.chart-reset').click(); await page.waitForTimeout(400);
    assert.deepEqual(await yAxis(), opened);
    // Two series of very different size: one axis each, and each fits its own series as the zoom moves.
    const axes = () => page.evaluate(() => { const o = viewerTest.testChart().getOption(); return { y: o.yAxis.map(y => [y.min, y.max, y.position, y.splitLine.show, y.axisLabel.customValues.length]), names: o.series.map(s => s.name) }; });
    await plot(Array.from({ length: 200 }, (_, i) => [new Date(at(i)).toISOString(), 4 + Math.sin(i / 9), -1000 * i]));
    const two = await axes();
    assert.deepEqual(two.names, ['a (LHS)', 'b (RHS)']);
    assert.deepEqual(two.y.map(y => y.slice(2)), [['left', true, 8], ['right', false, 8]]);
    assert.ok(two.y[0][0] > 2.8 && two.y[0][1] < 5.2 && two.y[1][0] < -199000, JSON.stringify(two));
    await page.evaluate(() => {
      window.dual = []; const chart = viewerTest.testChart();
      chart.getZr().on('rendered', () => { const r = chart.getModel().getComponent('grid').coordinateSystem.getRect(); dual.push(`${r.x.toFixed(1)} ${(r.x + r.width).toFixed(1)}`); });
    });
    await page.mouse.move(canvasBox.x + canvasBox.width * 0.4, canvasBox.y + canvasBox.height / 2);
    for (let i = 0; i < 12; i++) { await page.mouse.wheel(0, -100); await page.waitForTimeout(16); }
    await page.waitForTimeout(100);
    const zoomedTwo = await axes();
    assert.ok(zoomedTwo.y[1][1] - zoomedTwo.y[1][0] < 100000, JSON.stringify(zoomedTwo));
    assert.equal(await page.evaluate(() => new Set(dual).size), 1, 'neither edge of the plot moves');
    await page.evaluate(() => viewerTest.testChart().dispatchAction({ type: 'legendToggleSelect', name: 'b (RHS)' }));
    await page.waitForTimeout(100);
    assert.deepEqual((await axes()).y[1], zoomedTwo.y[1], 'the axis of a hidden series stays');
    await page.locator('.chart-reset').click(); await page.waitForTimeout(100);
    assert.deepEqual((await axes()).y, two.y);
    await page.evaluate(() => viewerTest.testChart().dispatchAction({ type: 'legendToggleSelect', name: 'b (RHS)' }));
    const span2 = await page.evaluate(x => x.map(v => viewerTest.testChart().convertToPixel({ gridIndex: 0 }, [v, 4])), [at(50), at(90)]);
    await page.mouse.move(canvasBox.x + span2[0][0], canvasBox.y + 200); await page.mouse.down();
    await page.mouse.move(canvasBox.x + span2[1][0], canvasBox.y + 210, { steps: 8 }); await page.mouse.up(); await page.waitForTimeout(250);
    const draggedTwo = (await axes()).y[1];
    assert.ok(draggedTwo[0] > -95000 && draggedTwo[1] < -45000, JSON.stringify(draggedTwo));
    // Scrolling: every frame drawn has the axis of its own zoom, and the plot's left edge never moves,
    // also with a near-zero value whose label was sixteen decimals long.
    await plot(Array.from({ length: 200 }, (_, i) => [new Date(at(i)).toISOString(), i === 0 ? 2e-14 : 4 + Math.sin(i) / 10 + (i === 40 ? 21 : 0), null]));
    assert.ok((await yAxis()).labels.every(l => l.length < 8), JSON.stringify((await yAxis()).labels));
    await page.evaluate(() => {
      window.frames = []; const chart = viewerTest.testChart();
      chart.getZr().on('rendered', () => {
        const m = chart.getModel(), [x0, x1] = m.getComponent('xAxis').axis.scale.getExtent(), [y0, y1] = m.getComponent('yAxis').axis.scale.getExtent();
        const ys = m.getSeriesByIndex(0).option.data.filter(p => p[0] >= x0 && p[0] <= x1 && p[1] !== null).map(p => p[1]);
        frames.push({ left: m.getComponent('grid').coordinateSystem.getRect().x, fill: (Math.max(...ys) - Math.min(...ys)) / (y1 - y0), n: ys.length });
      });
    });
    await page.mouse.move(canvasBox.x + canvasBox.width * 0.6, canvasBox.y + canvasBox.height / 2);
    for (let i = 0; i < 25; i++) { await page.mouse.wheel(0, i < 15 ? -60 : 60); await page.waitForTimeout(16); }
    await page.waitForTimeout(100);
    const frames = await page.evaluate(() => window.frames);
    assert.ok(frames.length > 10, 'the scroll was drawn as it went');
    assert.equal(new Set(frames.map(f => f.left.toFixed(1))).size, 1, 'the left edge moved: ' + JSON.stringify(frames));
    assert.ok(frames.every(f => f.n < 2 || f.fill > 0.8), 'a frame was drawn with an axis that did not fit: ' + JSON.stringify(frames));
    // A zoom onto a single row does not happen, though it holds a point of each series.
    await zoomTo({ startValue: at(100), endValue: at(110) });
    const few = await yAxis();
    await zoomTo({ startValue: at(104.5), endValue: at(105.5) });
    assert.deepEqual(await yAxis(), few);
    assert.deepEqual((await page.evaluate(() => viewerTest.testChart().getModel().getComponent('xAxis').axis.scale.getExtent())).map(v => Math.round((v - at(0)) / 86400000)), [100, 110]);
    // A zoom onto nothing or one point does not happen, from the whole plot or from a zoomed one, by wheel or by drag.
    const days = [0, 2, 28, 30];
    await plot(days.map(d => [new Date(at(d)).toISOString(), d, 30 - d]));
    const wide = await yAxis();
    await zoomTo({ startValue: at(10), endValue: at(20) });
    assert.deepEqual(await yAxis(), wide); assert.deepEqual(await range(), [0, 100]);
    await zoomTo({ startValue: at(1), endValue: at(20) });
    assert.deepEqual(await range(), [0, 100], 'one row in view is refused');
    await zoomTo({ startValue: at(1), endValue: at(28.5) });
    assert.notDeepEqual(await range(), [0, 100], 'two rows are not');
    await page.locator('.chart-reset').click(); await page.waitForTimeout(100);
    const view = () => page.evaluate(() => viewerTest.testChart().getModel().getComponent('xAxis').axis.scale.getExtent());
    await page.evaluate(days => { window.empty = 0; const c = viewerTest.testChart();
      c.getZr().on('rendered', () => { const [a, b] = c.getModel().getComponent('xAxis').axis.scale.getExtent(); if (days.filter(d => d >= a && d <= b).length < 2) empty++; }); }, days.map(at));
    await page.mouse.move(canvasBox.x + canvasBox.width / 2, canvasBox.y + 200);
    for (let i = 0; i < 40; i++) { await page.mouse.wheel(0, -60); await page.waitForTimeout(16); }
    const held = await view();
    assert.ok(days.filter(d => at(d) >= held[0] && at(d) <= held[1]).length >= 2, 'the wheel stopped with two points in view');
    await page.mouse.down(); await page.mouse.move(canvasBox.x + canvasBox.width / 2 + 60, canvasBox.y + 200, { steps: 6 }); await page.mouse.up(); await page.waitForTimeout(250);
    assert.deepEqual(await view(), held, 'an empty drag changes nothing');
    assert.equal(await page.evaluate(() => empty), 0, 'no view with fewer than two points was drawn');
    for (let i = 0; i < 60; i++) { await page.mouse.wheel(0, 60); await page.waitForTimeout(8); }
    assert.deepEqual(await range(), [0, 100], 'zooming out still works');
    // Categories count by position.
    await plot(Array.from({ length: 20 }, (_, i) => ['r' + i, i, null]), { xAxisMode: 'category' });
    await zoomTo({ startValue: 5, endValue: 9 });
    const cat = await yAxis();
    assert.deepEqual([cat.ticks[0], cat.ticks.at(-1)], [5, 9]);
    // Snap is on while the detail popup is, as in helpers_echarts.R.
    assert.equal(await page.evaluate(() => viewerTest.testChart().getOption().tooltip[0].axisPointer.snap), true);
    // Styled page: the corner readout must never take the pointer from the chart.
    assert.equal(await page.evaluate(() => getComputedStyle(document.querySelector('.chart-readout')).pointerEvents), 'none');
    assert.deepEqual(errors, []);
    // The legend: one sample per name with the series' own dash, and never over the x labels, also after a resize.
    const legendRows = () => page.evaluate(async () => {
      await new Promise(resolve => setTimeout(resolve, 80));
      const chart = viewerTest.testChart();
      const list = chart.getZr().storage.getDisplayList(true).map(el => {
        const box = el.getBoundingRect().clone(); box.applyTransform(el.getComputedTransform?.() ?? el.transform);
        return { type: el.type, text: el.style.text, dash: el.style.lineDash, opacity: el.style.opacity, top: box.y, bottom: box.y + box.height, left: box.x, right: box.x + box.width };
      });
      const names = list.filter(el => el.type === 'tspan' && String(el.text).startsWith('Series '));
      const years = list.filter(el => el.type === 'tspan' && /^20\d\d$/.test(String(el.text)));
      return { names: names.length, rows: new Set(names.map(n => Math.round(n.top))).size, top: Math.min(...names.map(n => n.top)), right: Math.max(...names.map(n => n.right)), years: years.length, labels: Math.max(...years.map(y => y.bottom)), width: chart.getWidth() };
    });
    await page.evaluate(() => {
      const names = Array.from({ length: 9 }, (_, i) => `Series ${i + 1}, a fairly long column name`);
      window.postMessage({ command: 'chart', xColumn: 'd', yColumns: names, columns: ['d', ...names], rows: Array.from({ length: 40 }, (_, i) => [`20${String(i % 25 + 1).padStart(2, '0')}-01-01`, ...names.map((_, k) => i + k)]), xAxisMode: 'time', frequency: 'annual', truncated: false, maxPoints: 1000 }, '*');
    });
    const wideLegend = await legendRows();
    await page.addStyleTag({ content: '.chart-canvas{width:480px !important}' });
    await page.evaluate(() => window.dispatchEvent(new Event('resize')));
    const narrowLegend = await legendRows();
    for (const l of [wideLegend, narrowLegend]) {
      assert.equal(l.names, 9);
      assert.ok(l.years > 0 && l.rows > 1 && l.top >= l.labels && l.right <= l.width, JSON.stringify(l));
    }
    assert.ok(narrowLegend.rows > wideLegend.rows, 'a narrower chart needs more legend rows');
    console.log('Chrome chart checks passed: 200,000 points, exact tooltip, markers, threshold, wheel/brush/reset, scatter, categories, gaps and legend.');
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
