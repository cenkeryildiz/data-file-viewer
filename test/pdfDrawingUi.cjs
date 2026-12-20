// Shapes, Sketch and Text box in a real Chromium, with the viewer's functions and the engine calls recorded.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { chromium } = require('playwright');
const source = fs.readFileSync(path.join(__dirname, '../media/pdf-vscode/drawing.js'), 'utf8');
const style = fs.readFileSync(path.join(__dirname, '../media/pdf-vscode/drawing.css'), 'utf8') + fs.readFileSync(path.join(__dirname, '../media/pdf-vscode/interface.css'), 'utf8');

const sandbox = {}; sandbox.globalThis = sandbox; vm.runInNewContext(source, sandbox);
const plain = value => JSON.parse(JSON.stringify(value));
const { geometry, hit, dragged } = sandbox.DfvDrawing;
const P = { width: 200, height: 200 };
assert.deepEqual(plain(geometry('box', [{ x: 90, y: 80 }, { x: 10, y: 20 }], P)), { rect: [10, 20, 90, 80] });
assert.deepEqual(plain(geometry('arrow', [{ x: 90, y: 80 }, { x: 10, y: 20 }], P)), { from: [90, 80], to: [10, 20] });
assert.deepEqual(plain(geometry('box', [{ x: 190, y: 190 }], P)), { rect: [100, 155, 200, 200] }, 'a click on the edge keeps the default box on the page');
assert.throws(() => geometry('ink', [{ x: 10, y: 20 }, { x: 10, y: 20 }], P), /Drag/);
const callout = plain(geometry('callout', [{ x: 20, y: 20 }, { x: 120, y: 60 }], P));
assert.deepEqual(callout.rect, [20, 20, 120, 60]); assert.ok(callout.knee[1] > 60 && callout.point[1] > callout.knee[1], 'the leader leaves below');
const low = plain(geometry('callout', [{ x: 20, y: 150 }, { x: 120, y: 190 }], P));
assert.ok(low.knee[1] < 150 && low.point[1] < low.knee[1], 'the leader leaves above when the page ends');
const small = { page: 0, xref: 1, kind: 'Square', edit_rect: [10, 10, 60, 60] }, big = { page: 0, xref: 2, kind: 'FreeText', edit_rect: [0, 0, 100, 100] };
assert.equal(hit([big, small], 0, { x: 10, y: 15 }).xref, 1, 'the smallest shape under the point');
assert.equal(hit([small], 0, { x: 35, y: 35 }), null, 'inside an empty rectangle is not a hit');
assert.equal(hit([small], 1, { x: 10, y: 15 }), null);
assert.equal(hit([{ page: 0, xref: 3, kind: 'Highlight', edit_rect: [0, 0, 50, 50] }], 0, { x: 10, y: 10 }), null, 'highlights are not shapes');
const diagonal = { page: 0, xref: 4, kind: 'Line', edit_rect: [0, 0, 100, 100] };
assert.ok(hit([diagonal], 0, { x: 50, y: 52 }) && hit([diagonal], 0, { x: 50, y: 20 }) === null);
assert.deepEqual(plain(dragged([10, 10, 50, 50], '', 0, 0, -30, 5, P)), [0, 15, 40, 55], 'a move stops at the page edge');
assert.deepEqual(plain(dragged([10, 10, 50, 50], 'se', 90, 70, 0, 0, P)), [10, 10, 90, 70]);
assert.deepEqual(plain(dragged([10, 10, 50, 50], 'nw', 60, 60, 0, 0, P)), [46, 46, 50, 50], 'a handle cannot cross the opposite edge');

(async () => {
  const browser = await chromium.launch({ channel: process.env.CI ? undefined : 'chrome', headless: true, args: ['--disable-gpu'] });
  const page = await browser.newPage({ viewport: { width: 900, height: 800 } });
  async function boot(supported = true) {
    await page.setContent('<body class="vscode-light"><div id="toolbar"></div><div id="workspace-parking"></div><main id="stage" tabindex="-1"><div id="pages"><div class="page" id="page-0" style="position:relative;width:400px;height:400px;background:#fff;margin:20px"></div></div></main></body>');
    await page.addStyleTag({ content: style });
    await page.evaluate(supported => {
      window.S = { doc: { doc: 'd1', layout: 'l1', palette: [[1, .9, .3], [.6, 1, .6], [.5, .8, 1], [1, .6, .8], [.8, .6, 1]], pages: [{ index: 0, width: 200, height: 200, geo: 'g1' }] }, revision: 3, zoom: 1 };
      window.PDFUI = { addTool() {}, workspace: () => 'annotate', workspaceChanged() {}, revisionChanged() {}, documentChanged() {} };
      window.RECENT_COLORS = {}; window.RECENT_COLORS_KEY = 'test.recent';
      window.recentColors = kind => RECENT_COLORS[kind] || [];
      window.markColors = () => [...S.doc.palette];
      window.rgb = c => `rgb(${c.map(v => Math.round(v * 255)).join(',')})`;
      window.toHex = c => '#' + c.map(v => Math.round(v * 255).toString(16).padStart(2, '0')).join('');
      window.fromHex = hex => [1, 3, 5].map(i => Math.round(parseInt(hex.slice(i, i + 2), 16) / 255 * 1e4) / 1e4);
      window.log = []; window.calls = []; window.blocked = ''; window.annots = []; window.refuseDrawing = false;
      window.CHANGE_LABEL = {};
      window.setActiveMarkup = window.formulaMode = window.clearSelection = () => {};
      window.toast = (...args) => log.push(['toast', ...args]);
      window.undoBlocked = () => blocked;
      window.afterEdit = async r => { S.revision = r.revision; PDFUI.revisionChanged(); };
      window.refreshNotes = async () => {}; window.refreshUndo = () => {}; window.staleGeometry = async () => {}; window.resync = async () => {};
      window.mutate = async (op, body) => {
        if (op === 'annot.delete') { calls.push({ op, args: body }); S.revision++; annots = annots.filter(a => a.xref !== body.xref); PDFUI.revisionChanged(); return; }
        try { const result = await dfvRequest(op, body); await afterEdit(result); return result; }
        catch (error) { toast(error.body?.detail ?? error.message, 'err'); return null; }
      };
      window.pagePoint = (ev, onPage) => {
        const el = onPage === undefined ? ev.target.closest?.('.page') : document.getElementById('page-' + onPage);
        if (!el) return null;
        const r = el.getBoundingClientRect(), clamp = (v, hi) => onPage === undefined ? v : Math.max(0, Math.min(hi, v));
        return { index: 0, x: clamp((ev.clientX - r.left) / 2, 200), y: clamp((ev.clientY - r.top) / 2, 200) };
      };
      window.dfvRequest = async (op, args) => {
        if (op === 'get_capabilities') return { edit_kinds: supported ? ['annot.draw', 'annot.move', 'annot.resize', 'annot.style', 'annot.delete'] : [] };
        if (op === 'list_annotations') return { doc: 'd1', revision: S.revision, annots };
        calls.push({ op, args });
        if (op === 'annot.draw') {
          if (refuseDrawing) throw { refused: true, status: 422, body: { detail: 'Text boxes currently need ASCII text.' } };
          const rect = args.rect || (args.from ? [Math.min(args.from[0], args.to[0]), Math.min(args.from[1], args.to[1]), Math.max(args.from[0], args.to[0]), Math.max(args.from[1], args.to[1])] : [10, 10, 60, 60]);
          annots = [...annots, { xref: 7, page: 0, kind: 'Square', rect, edit_rect: rect }];
          return { doc: 'd1', layout: 'l1', revision: S.revision + 1, annotation: { page: 0, xref: 7, kind: 'Square' } };
        }
        if (op === 'annot.move') { const [dx, dy] = args.delta; annots = annots.map(a => ({ ...a, edit_rect: [a.edit_rect[0] + dx, a.edit_rect[1] + dy, a.edit_rect[2] + dx, a.edit_rect[3] + dy] })); }
        if (op === 'annot.resize') annots = annots.map(a => ({ ...a, edit_rect: args.rect }));
        return { doc: 'd1', layout: 'l1', revision: S.revision + 1 };
      };
      window.api = window.dfvRequest;
    }, supported);
    await page.addScriptTag({ content: source });
    await page.evaluate(() => document.getElementById('toolbar').append(document.getElementById('shapes-tools')));
  }
  const box = () => page.locator('#page-0').boundingBox();
  async function drag(a, b, steps = 5) {
    const r = await box();
    await page.mouse.move(r.x + a[0] * 2, r.y + a[1] * 2); await page.mouse.down();
    await page.mouse.move(r.x + b[0] * 2, r.y + b[1] * 2, { steps }); await page.mouse.up();
  }
  const lastCall = op => page.evaluate(op => calls.filter(c => c.op === op).at(-1), op);
  const chooseShape = async name => { await page.locator('#shape-menu-toggle').click(); await page.locator(`#shape-pop [aria-label="${name}"]`).click(); };
  const settled = () => page.waitForFunction(() => !!document.querySelector('.shape-sel') || !document.querySelector('.shape-preview'));
  try {
    await boot();
    // The bar: icon buttons with names, one popover with the five shapes.
    const names = await page.locator('#shapes-tools .tbtn').evaluateAll(els => els.map(e => e.getAttribute('aria-label')));
    assert.deepEqual(names, ['Shapes', 'Sketch', 'Text box', 'Border colour', 'Fill colour', 'Line thickness']);
    assert.equal(await page.locator('#shapes-tools .tbtn').evaluateAll(els => els.every(e => e.title === e.getAttribute('aria-label') && e.textContent.trim() === '')), true, 'icons, not words');
    await page.locator('#shape-menu-toggle').focus(); await page.keyboard.press('Enter');
    assert.deepEqual(await page.locator('#shape-pop button').evaluateAll(els => els.map(e => e.getAttribute('aria-label'))), ['Rectangle', 'Oval', 'Line', 'Arrow', 'Callout']);
    assert.equal(await page.locator('#shape-menu-toggle').getAttribute('aria-expanded'), 'true');
    await page.keyboard.press('ArrowRight'); assert.equal(await page.evaluate(() => document.activeElement.getAttribute('aria-label')), 'Oval');
    await page.keyboard.press('Escape');
    assert.equal(await page.locator('#shape-pop').isHidden(), true); assert.equal(await page.evaluate(() => document.activeElement.id), 'shape-menu-toggle');

    // Rectangle: pick, drag, one engine call with the default style, selected with handles; Esc deselects.
    await chooseShape('Rectangle');
    assert.equal(await page.locator('#shape-menu-toggle').getAttribute('aria-pressed'), 'true');
    await drag([20, 30], [100, 80]); await page.locator('.shape-sel').waitFor();
    let drawn = await lastCall('annot.draw');
    assert.deepEqual(drawn.args, { doc: 'd1', expected_revision: 3, page: 0, geo: 'g1', shape: 'box', contents: '', color: [0, 0, 0], width: 2, rect: [20, 30, 100, 80] });
    assert.equal(await page.locator('#shape-menu-toggle').getAttribute('aria-pressed'), 'false', 'one shape, then the tool is off');
    assert.equal(await page.locator('.shape-h').count(), 4);
    assert.equal(await page.locator('#shape-fill').isDisabled(), false, 'rectangles can be filled after drawing');

    // Style of the selected shape: colour and thickness go to the engine, no coordinates anywhere.
    await page.locator('#shape-border').click(); await page.locator('#shape-pop [aria-label="Blue"]').click();
    await page.waitForFunction(() => calls.some(c => c.op === 'annot.style'));
    assert.deepEqual((await lastCall('annot.style')).args, { doc: 'd1', expected_revision: 4, xref: 7, color: [.5, .8, 1] });
    await page.locator('#shape-width').click(); await page.locator('#shape-pop [aria-label="Thick"]').click();
    await page.waitForFunction(() => calls.filter(c => c.op === 'annot.style').length === 2);
    assert.deepEqual((await lastCall('annot.style')).args, { doc: 'd1', expected_revision: 5, xref: 7, width: 4 });

    await page.locator('#shape-fill').click(); await page.locator('#shape-pop [aria-label="Green"]').click();
    await page.waitForFunction(() => calls.filter(c => c.op === 'annot.style').length === 3);
    assert.deepEqual((await lastCall('annot.style')).args.fill, [.6, 1, .6]);
    await page.locator('#shape-fill').click(); await page.locator('#shape-pop [aria-label="No fill"]').click();
    await page.waitForFunction(() => calls.filter(c => c.op === 'annot.style').length === 4);
    assert.equal((await lastCall('annot.style')).args.fill, null);

    // Move and resize by dragging.
    const r0 = await box();
    await drag([60, 55], [80, 65]);
    await page.waitForFunction(() => calls.some(c => c.op === 'annot.move'));
    assert.deepEqual((await lastCall('annot.move')).args.delta, [20, 10]);
    const handle = await page.locator('.shape-h[data-h="se"]').boundingBox();
    await page.mouse.move(handle.x + 4, handle.y + 4); await page.mouse.down(); await page.mouse.move(handle.x + 24, handle.y + 44, { steps: 4 }); await page.mouse.up();
    await page.waitForFunction(() => calls.some(c => c.op === 'annot.resize'));
    const resized = (await lastCall('annot.resize')).args.rect;
    assert.ok(resized[0] === 40 && resized[1] === 40 && Math.abs(resized[2] - 130) < 1 && Math.abs(resized[3] - 110) < 1, `resized to ${resized}`);

    // Delete key removes it; Escape and clicking away deselect.
    await page.locator('.shape-sel').focus(); await page.keyboard.press('Delete');
    await page.waitForFunction(() => calls.some(c => c.op === 'annot.delete'));
    assert.deepEqual((await lastCall('annot.delete')).args, { xref: 7, doc: 'd1' });
    await page.waitForFunction(() => !document.querySelector('.shape-sel'));

    // The new shape uses the last chosen look, fill included; Oval, Line and Arrow take their own geometry.
    await page.locator('#shape-fill').click(); await page.locator('#shape-pop [aria-label="Pink"]').click();
    await chooseShape('Oval'); await drag([10, 10], [60, 40]); await settled();
    drawn = await lastCall('annot.draw');
    assert.deepEqual([drawn.args.shape, drawn.args.color, drawn.args.fill, drawn.args.width], ['ellipse', [.5, .8, 1], [1, .6, .8], 4]);
    await page.keyboard.press('Escape'); await page.waitForFunction(() => !document.querySelector('.shape-sel'));
    await chooseShape('Line'); await drag([10, 100], [90, 150]); await settled();
    drawn = await lastCall('annot.draw'); assert.deepEqual([drawn.args.shape, drawn.args.from, drawn.args.to, 'fill' in drawn.args], ['line', [10, 100], [90, 150], false]);
    await page.keyboard.press('Escape');
    await chooseShape('Arrow'); await drag([100, 150], [20, 110]); await settled();
    drawn = await lastCall('annot.draw'); assert.deepEqual([drawn.args.shape, drawn.args.from, drawn.args.to], ['arrow', [100, 150], [20, 110]]);
    await page.keyboard.press('Escape');

    // Sketch: the whole stroke; Esc during a mode draws nothing.
    await page.locator('#shape-sketch').click(); assert.equal(await page.locator('#shape-sketch').getAttribute('aria-pressed'), 'true');
    await page.keyboard.press('Escape'); assert.equal(await page.locator('#shape-sketch').getAttribute('aria-pressed'), 'false');
    const before = await page.evaluate(() => calls.length); await drag([30, 30], [70, 70]);
    assert.equal(await page.evaluate(() => calls.length), before, 'no drawing without a tool');
    await page.locator('#shape-sketch').click(); await drag([30, 30], [70, 90], 12); await settled();
    drawn = await lastCall('annot.draw'); assert.equal(drawn.args.shape, 'ink'); assert.ok(drawn.args.strokes[0].length > 5); assert.deepEqual(drawn.args.strokes[0][0], [30, 30]);
    await page.keyboard.press('Escape');

    // Text box and callout: drag, type where it will sit, Ctrl+Enter places it; Esc discards.
    await page.locator('#shape-text').click(); await drag([20, 120], [120, 160]);
    await page.locator('textarea.shape-text').waitFor(); await page.keyboard.type('Hello'); await page.keyboard.press('Control+Enter');
    await page.waitForFunction(() => !document.querySelector('textarea.shape-text'));
    drawn = await lastCall('annot.draw'); assert.deepEqual([drawn.args.shape, drawn.args.contents, drawn.args.rect], ['text', 'Hello', [20, 120, 120, 160]]);
    await page.keyboard.press('Escape');
    await chooseShape('Callout'); await drag([20, 20], [120, 60]);
    await page.locator('textarea.shape-text').waitFor(); await page.keyboard.type('Note'); await page.locator('#page-0').click({ position: { x: 380, y: 380 } });
    await page.waitForFunction(() => !document.querySelector('textarea.shape-text'));
    drawn = await lastCall('annot.draw'); assert.deepEqual([drawn.args.shape, drawn.args.contents], ['callout', 'Note']); assert.ok(drawn.args.knee && drawn.args.point);
    await page.keyboard.press('Escape');
    await page.locator('#shape-text').click(); await drag([20, 120], [120, 160]); await page.locator('textarea.shape-text').waitFor(); await page.locator('textarea.shape-text').press('Escape');
    await page.waitForFunction(() => !document.querySelector('textarea.shape-text') && document.getElementById('shape-text').getAttribute('aria-pressed') === 'false');
    const calls1 = await page.evaluate(() => calls.length);
    await page.locator('#shape-text').click(); await drag([20, 120], [120, 160]); await page.locator('textarea.shape-text').waitFor(); await page.locator('textarea.shape-text').blur();
    assert.equal(await page.evaluate(() => calls.length), calls1, 'an empty text box is not placed'); await page.keyboard.press('Escape');

    // A refusal keeps what was typed and says why.
    await page.evaluate(() => { refuseDrawing = true; });
    await page.locator('#shape-text').click(); await drag([20, 120], [120, 160]); await page.locator('textarea.shape-text').waitFor(); await page.keyboard.type('x'); await page.keyboard.press('Control+Enter');
    await page.waitForFunction(() => log.some(l => l[0] === 'toast' && /ASCII/.test(l[1])));
    assert.equal(await page.locator('textarea.shape-text').inputValue(), 'x'); await page.keyboard.press('Escape');

    // Selecting what is already there: its outline, not the empty inside.
    await boot(); await page.evaluate(() => { annots = [{ xref: 9, page: 0, kind: 'Square', rect: [20, 20, 120, 100], edit_rect: [20, 20, 120, 100] }]; });
    const b = await box();
    await page.mouse.click(b.x + 70 * 2, b.y + 60 * 2); assert.equal(await page.locator('.shape-sel').count(), 0, 'the empty inside stays a click on the page');
    await page.mouse.click(b.x + 20 * 2, b.y + 60 * 2); await page.locator('.shape-sel').waitFor();
    await page.mouse.click(b.x + 160 * 2, b.y + 160 * 2); await page.waitForFunction(() => !document.querySelector('.shape-sel'));
    await page.mouse.click(b.x + 20 * 2, b.y + 60 * 2); await page.locator('.shape-sel').waitFor();
    await page.evaluate(() => { PDFUI.workspace = () => 'edit'; PDFUI.workspaceChanged('edit'); }); assert.equal(await page.locator('.shape-sel').count(), 0, 'leaving Annotate puts the handles away');

    // Undo labels and a document the engine cannot draw on.
    assert.deepEqual(await page.evaluate(() => Object.keys(CHANGE_LABEL).sort()), ['annot.draw', 'annot.move', 'annot.resize', 'annot.style']);
    await boot(false);
    for (const id of ['shape-menu-toggle', 'shape-sketch', 'shape-text', 'shape-border', 'shape-fill', 'shape-width']) assert.equal(await page.locator('#' + id).isDisabled(), true, id);
  } finally { await browser.close(); }
  console.log('PASS shapes UI: geometry, menus and keyboard, every shape, style, move, resize, delete, text entry, selection and capabilities');
})().catch(error => { console.error(error); process.exitCode = 1; });
