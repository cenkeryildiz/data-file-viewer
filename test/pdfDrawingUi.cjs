// Source-only until the combined D gate: real drawing layer in Chromium, with engine calls recorded.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { chromium } = require('playwright');
const source = fs.readFileSync(path.join(__dirname, '../media/pdf-vscode/drawing.js'), 'utf8');
const style = fs.readFileSync(path.join(__dirname, '../media/pdf-vscode/drawing.css'), 'utf8');
const bookmarkSource = fs.readFileSync(path.join(__dirname, '../media/pdf-vscode/bookmarks.js'), 'utf8');
const sandbox = {}; sandbox.globalThis = sandbox; vm.runInNewContext(source, sandbox);
const plain = value => JSON.parse(JSON.stringify(value));
const { geometry, hit } = sandbox.DfvDrawing;
assert.deepEqual(plain(geometry('box', [{ x: 90, y: 80 }, { x: 10, y: 20 }], { width: 200, height: 200 })), { rect: [10, 20, 90, 80] });
assert.deepEqual(plain(geometry('arrow', [{ x: 90, y: 80 }, { x: 10, y: 20 }], { width: 200, height: 200 })), { from: [90, 80], to: [10, 20] });
assert.throws(() => geometry('ink', [{ x: 10, y: 20 }, { x: 10, y: 20 }], {}), /Drag/);
const small = { page: 0, xref: 1, rect: [10, 10, 20, 20] }, big = { page: 0, xref: 2, rect: [0, 0, 100, 100] };
assert.equal(hit([big, small], 0, { x: 15, y: 15 }).xref, 1);
assert.equal(hit([small], 1, { x: 15, y: 15 }), null);

(async () => {
  const browser = await chromium.launch({ channel: process.env.CI ? undefined : 'chrome', headless: true, args: ['--disable-gpu'] });
  const page = await browser.newPage({ viewport: { width: 900, height: 800 } });
  page.on('dialog', dialog => dialog.accept());
  async function boot(supported = true) {
    await page.setContent('<div id="toolbar"></div><div id="workspace-parking"></div><main id="stage" tabindex="-1"><div id="pages"><div class="page" id="page-0" style="width:400px;height:400px;background:#fff;margin:20px"></div></div></main>');
    await page.addStyleTag({ content: style });
    await page.evaluate(supported => {
      window.bookmarkReadFailure = false;
      window.S = { doc: { doc: 'd1', layout: 'l1', pages: [{ index: 0, width: 200, height: 200, geo: 'g1' }] }, revision: 3, currentPage: 0 };
      window.NOTES = { doc: 'd1', byXref: new Map() };
      window.PDFUI = { addTool() {}, workspaceChanged() {} };
      window.log = []; window.calls = []; window.blocked = '';
      window.formulaMode = window.setActiveMarkup = () => {};
      window.toast = (...args) => log.push(['toast', ...args]);
      window.undoBlocked = () => blocked;
      window.afterEdit = async r => { S.revision = r.revision; log.push('afterEdit'); };
      window.refreshNotes = async () => log.push('refreshNotes');
      window.refreshUndo = () => log.push('refreshUndo');
      window.staleGeometry = async () => log.push('staleGeometry');
      window.resync = async () => log.push('resync');
      window.pagePoint = (ev, onPage) => {
        const el = onPage === undefined ? ev.target.closest?.('.page') : document.getElementById('page-' + onPage);
        if (!el) return null;
        const r = el.getBoundingClientRect();
        return { index: 0, x: Math.max(0, Math.min(200, (ev.clientX - r.left) / 2)), y: Math.max(0, Math.min(200, (ev.clientY - r.top) / 2)) };
      };
      window.response = async () => ({ doc: 'd1', layout: 'l1', revision: 4, reason: 'Comment saved.' });
      window.dfvRequest = async (op, args) => {
        if (op === 'get_capabilities') return { edit_kinds: supported ? ['annot.draw', 'annot.move', 'annot.resize', 'annot.style', 'annot.reply', 'annot.review'] : [] };
        calls.push({ op, args });
        if (op === 'list_annotations') return { doc: 'd1', revision: S.revision, annots: [{ xref: 7, page: 0, kind: 'Square', rect: [20, 30, 100, 80], edit_rect: [20, 30, 100, 80] }] };
        return response(op, args);
      };
    }, supported);
    await page.addScriptTag({ content: source });
    await page.evaluate(() => document.getElementById('toolbar').append(document.getElementById('drawing-tools')));
  }
  async function drag(a, b) {
    const box = await page.locator('#page-0').boundingBox();
    await page.mouse.move(box.x + a[0] * 2, box.y + a[1] * 2); await page.mouse.down();
    await page.mouse.move(box.x + b[0] * 2, box.y + b[1] * 2, { steps: 5 }); await page.mouse.up();
  }
  async function clickPoint(x, y) {
    const box = await page.locator('#page-0').boundingBox(); await page.mouse.click(box.x + x * 2, box.y + y * 2);
  }
  async function bookmarkBoot(supported = true) {
    await boot();
    await page.evaluate(supported => {
      window.bookmarkResponse = async () => ({ doc: 'd1', layout: 'l1', revision: S.revision + 1, reason: 'Bookmarks updated.', bookmark_path: [1] });
      const previous = dfvRequest;
      window.dfvRequest = async (op, args) => {
        if (op === 'get_capabilities') return { edit_kinds: supported ? ['bookmark.add', 'bookmark.rename', 'bookmark.move', 'bookmark.target', 'bookmark.delete', 'bookmark.open', 'bookmark.promote'] : [] };
        if (op === 'get_navigation') { if (bookmarkReadFailure) throw Error('Read unavailable'); return { layout: 'l1', outline: [{ title: 'Original', path: [0], xref: 9, level: 1, dest: { page: 0 }, open: false }] }; }
        if (op === 'start_outline_analysis') return { analysis_id: 'a1', status: 'running', revision: S.revision, layout: 'l1' };
        if (op === 'read_outline_analysis') return { analysis_id: 'a1', status: 'complete', generation: 1, revision: S.revision, layout: 'l1', pages_scanned: 1, pages_total: 1, next_cursor: null,
          items: [{ title: 'Detected heading', level: 1, confidence: 'likely', dest: { page: 0 } }, { title: 'Uncertain heading', level: 2, confidence: 'uncertain', dest: { page: 0 } }] };
        if (op.startsWith('bookmark.')) { calls.push({ op, args }); return bookmarkResponse(op, args); }
        return previous(op, args);
      };
    }, supported);
    await page.addScriptTag({ content: bookmarkSource });
    await page.evaluate(() => document.getElementById('toolbar').append(document.getElementById('bookmark-tools')));
  }
  try {
    await boot();
    await page.locator('#drawing-create').click(); await drag([20, 30], [100, 80]);
    assert.equal(await page.locator('#drawing-dialog').evaluate(d => d.open), true);
    await page.locator('#drawing-apply').click();
    await page.waitForFunction(() => !document.getElementById('drawing-dialog').open);
    const drawn = await page.evaluate(() => calls.find(c => c.op === 'annot.draw'));
    assert.deepEqual(drawn.args.rect, [20, 30, 100, 80]);
    assert.deepEqual([drawn.args.doc, drawn.args.expected_revision, drawn.args.page, drawn.args.geo], ['d1', 3, 0, 'g1']);
    assert.deepEqual(await page.evaluate(() => log.filter(x => typeof x === 'string')), ['afterEdit', 'refreshNotes', 'refreshUndo']);

    await boot();
    await page.locator('#drawing-shape').selectOption('text'); await page.locator('#drawing-create').focus(); await page.keyboard.press('Enter');
    await page.locator('#drawing-text').fill('Keep this source');
    await page.evaluate(() => { response = async () => { throw { refused: true, status: 422, body: { detail: 'Unsupported text.' } }; }; });
    await page.locator('#drawing-apply').click();
    await page.waitForFunction(() => document.getElementById('drawing-status').textContent === 'Unsupported text.');
    assert.equal(await page.locator('#drawing-text').inputValue(), 'Keep this source');
    assert.equal(await page.locator('#drawing-apply').isEnabled(), true);
    await page.evaluate(() => { response = async () => { throw Error('lost response'); }; });
    await page.locator('#drawing-apply').click();
    await page.waitForFunction(() => document.getElementById('drawing-apply').disabled);
    assert.match(await page.locator('#drawing-status').textContent(), /will not be sent again/);
    assert.equal(await page.locator('#drawing-text').inputValue(), 'Keep this source');
    await page.locator('#drawing-cancel').click();

    await boot();
    await page.locator('#drawing-edit').click(); await clickPoint(50, 50);
    await page.locator('#drawing-dialog').waitFor({ state: 'visible' });
    await page.locator('#drawing-dx').fill('10'); await page.locator('#drawing-dy').fill('5'); await page.locator('#drawing-apply').click();
    await page.waitForFunction(() => !document.getElementById('drawing-dialog').open);
    assert.deepEqual(await page.evaluate(() => calls.find(c => c.op === 'annot.move').args), { doc: 'd1', expected_revision: 3, xref: 7, delta: [10, 5] });
    await page.locator('#drawing-edit').click(); await clickPoint(50, 50);
    await page.locator('#drawing-action').selectOption('review'); await page.locator('#drawing-state').selectOption('Accepted');
    await page.locator('#drawing-apply').click(); await page.waitForFunction(() => !document.getElementById('drawing-dialog').open);
    assert.deepEqual(await page.evaluate(() => calls.find(c => c.op === 'annot.review').args), { doc: 'd1', expected_revision: 4, xref: 7, state: 'Accepted' });

    await boot(false);
    assert.equal(await page.locator('#drawing-create').isDisabled(), true);
    assert.equal(await page.locator('#drawing-edit').isDisabled(), true);

    await bookmarkBoot();
    await page.locator('#bookmark-tools').focus(); await page.keyboard.press('Enter');
    await page.locator('#bookmark-name').fill('New İ'); await page.locator('#bookmark-apply').click();
    await page.waitForFunction(() => document.getElementById('bookmark-status').textContent === 'Bookmarks updated.');
    assert.deepEqual(await page.evaluate(() => calls.find(c => c.op === 'bookmark.add').args), { doc: 'd1', layout: 'l1', expected_revision: 3, title: 'New İ', page: 0, parent: [] });
    await page.locator('#bookmark-action').selectOption('rename'); await page.locator('#bookmark-name').fill('Retain this title');
    await page.evaluate(() => { bookmarkResponse = async () => { throw { refused: true, status: 422, body: { detail: 'Malformed bookmark tree.' } }; }; });
    await page.locator('#bookmark-apply').click();
    await page.waitForFunction(() => document.getElementById('bookmark-status').textContent === 'Malformed bookmark tree.');
    assert.equal(await page.locator('#bookmark-name').inputValue(), 'Retain this title');
    assert.equal(await page.locator('#bookmark-apply').isEnabled(), true);
    await page.evaluate(() => { bookmarkResponse = async () => { throw Error('lost response'); }; });
    await page.locator('#bookmark-apply').click(); await page.waitForFunction(() => document.getElementById('bookmark-apply').disabled);
    assert.equal(await page.locator('#bookmark-name').inputValue(), 'Retain this title');
    assert.match(await page.locator('#bookmark-status').textContent(), /check.*Undo/i);
    await page.locator('#bookmark-close').click();

    await bookmarkBoot(); await page.locator('#bookmark-tools').click(); await page.locator('#bookmark-name').fill('Saved title');
    await page.evaluate(() => { bookmarkResponse = async () => { bookmarkReadFailure = true; return { revision: 4, reason: 'Saved' }; }; });
    await page.locator('#bookmark-apply').click();
    await page.waitForFunction(() => document.getElementById('bookmark-status').textContent.startsWith('The bookmark edit was saved'));
    assert.equal(await page.locator('#bookmark-apply').isDisabled(), true);
    assert.equal(await page.evaluate(() => calls.filter(c => c.op.startsWith('bookmark.')).length), 1);
    await page.locator('#bookmark-close').click();

    await bookmarkBoot(); await page.locator('#bookmark-tools').click();
    await page.waitForFunction(() => document.getElementById('bookmark-status').textContent.startsWith('1 PDF bookmarks'));
    await page.locator('#bookmark-action').selectOption('promote'); await page.locator('#bookmark-detect').click();
    await page.locator('#bookmark-candidates input').first().waitFor();
    assert.equal(await page.locator('#bookmark-candidates input:checked').count(), 0);
    assert.equal(await page.evaluate(() => calls.filter(c => c.op.startsWith('bookmark.')).length), 0);
    assert.equal(await page.locator('#bookmark-apply').isDisabled(), true);
    await page.locator('#bookmark-candidates input').first().check(); await page.locator('#bookmark-apply').click();
    await page.waitForFunction(() => calls.some(c => c.op === 'bookmark.promote'));
    assert.deepEqual(await page.evaluate(() => calls.find(c => c.op === 'bookmark.promote').args), { doc: 'd1', layout: 'l1', expected_revision: 3, title: 'Detected headings', entries: [{ title: 'Detected heading', level: 1, page: 0 }] });
    await page.waitForFunction(() => !document.getElementById('bookmark-close').disabled); await page.locator('#bookmark-close').click();
    await bookmarkBoot(false); assert.equal(await page.locator('#bookmark-tools').isDisabled(), true);
  } finally { await browser.close(); }
  console.log('PASS drawing/bookmark UI: geometry, keyboard access, native bindings, drafts, outcome handling, explicit promotion and capabilities');
})().catch(error => { console.error(error); process.exitCode = 1; });
