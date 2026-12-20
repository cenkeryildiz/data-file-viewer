// The formula tools of the VS Code layer (media/pdf-vscode/formula.js): pure helpers under node, then the real layer script in Chrome over the
// viewer's own index.html with only its engine-facing globals stubbed (the same approach as test/pdfInterface.cjs).
// Usage: node test/pdfFormulaUi.cjs media/pdf/web/static
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { chromium } = require('playwright');

const layerDir = path.join(__dirname, '../media/pdf-vscode');
const layer = fs.readFileSync(path.join(layerDir, 'formula.js'), 'utf8');

// Pure helpers: the script exports them before it needs a host.
const sandbox = {}; sandbox.globalThis = sandbox;
vm.runInNewContext(layer, sandbox);
const { toUser, hit, refusalText } = sandbox.DfvFormula;
const page200 = { index: 0, width: 200, height: 200, rotation: 0 };
assert.deepEqual({ ...toUser(page200, { x: 50.004, y: 50 }) }, { x: 50, y: 50, space: 'display' }, 'the displayed point is sent as is; the engine owns the view matrix');
const small = { page: 0, xref: 1, rect: [40, 90, 70, 103] }, big = { page: 0, xref: 2, rect: [30, 75, 110, 115] };
assert.equal(hit([big, small], page200, { x: 50, y: 95 })?.xref, 1, 'the smaller formula wins where two overlap');
assert.equal(hit([big, small], page200, { x: 100, y: 95 })?.xref, 2);
assert.equal(hit([small], page200, { x: 50, y: 150 }), null);
assert.equal(hit([{ ...small, page: 1 }], page200, { x: 50, y: 95 }), null, 'other pages never match');
assert.equal(refusalText({ body: { reason: 'invalid_syntax', detail: 'Unexpected }' } }), 'Syntax error: Unexpected }');
assert.equal(refusalText({ body: { reason: 'missing_glyph', detail: 'No glyph for U+1F600.' } }), 'Missing symbol: No glyph for U+1F600.');
assert.equal(refusalText({ message: 'boom' }), 'boom');

async function main() {
  const staticDir = process.argv[2];
  assert(staticDir, 'Usage: node test/pdfFormulaUi.cjs <media/pdf/web/static>');
  const read = (file) => fs.readFileSync(path.join(staticDir, file), 'utf8');
  const html = read('index.html').replace(/<script\b[^>]*>[\s\S]*?<\/script>/gi, '').replace(/<link\b[^>]*>/gi, '');
  const css = [read('style.css'), ...fs.readdirSync(layerDir).filter((f) => f.endsWith('.css')).sort().map((f) => fs.readFileSync(path.join(layerDir, f), 'utf8'))];
  const browser = await chromium.launch({ channel: process.env.CI ? undefined : 'chrome', headless: true, args: ['--disable-gpu'] });
  try {
    const tab = await browser.newPage({ viewport: { width: 900, height: 700 } });
    const errors = [];
    tab.on('pageerror', (e) => errors.push(e.message));

    async function boot(kinds = ["formula.insert", "formula.replace"]) {
      await tab.setContent(html);
      for (const content of css) await tab.addStyleTag({ content });
      await tab.evaluate((kinds) => {
        document.body.className = 'vscode-light';
        const log = window.log = [], toasts = window.toasts = [];
        window.S = { doc: { doc: 'd1', pages: [{ index: 0, width: 200, height: 200, rotation: 0 }] }, revision: 3 };
        window.toast = (m, k) => toasts.push([m, k]);
        window.formulaMode = () => {};
        window.setActiveMarkup = () => {};
        window.undoBlocked = () => window.blockedBy || '';
        window.afterEdit = async (r) => log.push(['afterEdit', r.revision]);
        window.refreshNotes = () => {};
        window.refreshUndo = () => log.push('refreshUndo');
        window.staleGeometry = async () => { S.revision = 4; log.push('staleGeometry'); };
        window.resync = async () => log.push('resync');
        window.PDFUI = { added: [], addTool(id, ws, before) { this.added.push([id, ws, before]); }, workspaceChanged() {} };
        window.pagePoint = (ev) => {
          const w = ev.target.closest('.page'); if (!w) return null;
          const r = w.getBoundingClientRect(), p = S.doc.pages[0], k = p.width / r.width;
          return { index: 0, x: (ev.clientX - r.left) * k, y: (ev.clientY - r.top) * k };
        };
        const paper = document.createElement('div');
        paper.className = 'page'; paper.id = 'page-0'; paper.style.cssText = 'width:400px;height:400px;background:#fff;margin:20px';
        document.getElementById('pages').append(paper);
        window.calls = [];
        window.respond = async () => ({});
        window.dfvRequest = async (op, params) => {
          calls.push({ op, params });
          if (op === 'get_capabilities') return { edit_kinds: kinds, methods: ['list_formulas'] };
          return respond(op, params);
        };
      }, kinds);
      await tab.addScriptTag({ content: layer });
      await tab.waitForFunction(() => calls.some((c) => c.op === 'get_capabilities'));
    }
    const origin = async () => { const b = await tab.locator('#page-0').boundingBox(); return (x, y) => [b.x + x, b.y + y]; };
    const clickPage = async (x, y) => { const at = (await origin())(x, y); await tab.mouse.click(at[0], at[1]); };
    const calls = (op) => tab.evaluate((op) => calls.filter((c) => c.op === op).map((c) => c.params), op);
    const status = () => tab.locator('#formula-box-status').textContent();
    const refuse = (status, reason, detail) => tab.evaluate(([status, reason, detail]) => {
      window.respond = async () => { throw Object.assign(new Error(detail), { refused: true, status, body: { reason, detail } }); };
    }, [status, reason, detail]);

    // 1. Both tools join the Edit workspace after Replace Formula, and are armed one at a time.
    await boot();
    assert.deepEqual(await tab.evaluate(() => PDFUI.added), [['formula-insert', 'edit', 'stylegroup'], ['formula-edit', 'edit', 'stylegroup']]);
    await tab.evaluate(() => document.getElementById('toolbar').append(document.getElementById('formula-insert'), document.getElementById('formula-edit'))); // workspace.js does this for the active workspace
    await tab.locator('#formula-insert').click();
    assert.equal(await tab.locator('#formula-insert').getAttribute('aria-pressed'), 'true');
    await tab.locator('#formula-edit').click();
    assert.equal(await tab.locator('#formula-insert').getAttribute('aria-pressed'), 'false');
    assert.equal(await tab.locator('#formula-edit').getAttribute('aria-pressed'), 'true');
    await tab.locator('#formula-edit').click();
    assert.equal(await tab.locator('#formula-edit').getAttribute('aria-pressed'), 'false', 'pressing the armed tool again turns it off');
    assert.equal(await tab.locator('#pages.boxing').count(), 0);

    // 2. Insert: the click is the baseline origin in user space; Apply stays off until there is source.
    await tab.locator('#formula-insert').click();
    assert.equal(await tab.locator('#pages.boxing').count(), 1);
    await clickPage(100, 100); // 400 px page = 200 pt: 50 pt from the left, 50 pt from the top = y 150 up
    assert.ok(await tab.locator('#formula-box').evaluate((d) => d.open));
    assert.equal(await tab.locator('#formula-box-title').textContent(), 'Insert formula');
    assert.ok(await tab.locator('#formula-box-apply').isDisabled());
    await tab.locator('#formula-box-source').fill(String.raw`\frac{a}{b}`);
    assert.match(await status(), /^11 \/ 16,384 bytes$/);
    await tab.evaluate(() => { respond = async () => ({ revision: 4, reason: 'Formula added.', formula: { xref: 9 } }); });
    await tab.locator('#formula-box-apply').click();
    await tab.waitForFunction(() => !document.getElementById('formula-box').open);
    assert.deepEqual(await calls('formula.insert'), [{ doc: 'd1', expected_revision: 3, page: 0, x: 50, y: 50, space: 'display', source: String.raw`\frac{a}{b}`, display: false, size: 12 }]);
    assert.deepEqual(await tab.evaluate(() => log), [['afterEdit', 4], 'refreshUndo']);
    assert.deepEqual(await tab.evaluate(() => toasts.at(-1)), ['Formula added.', 'ok']);
    assert.equal(await tab.locator('#formula-insert').getAttribute('aria-pressed'), 'false', 'one-shot: the tool is released with the box');

    // 3. A typed refusal stays in the box, with the source kept; fixing it and applying again works.
    await tab.locator('#formula-insert').click();
    await clickPage(40, 40);
    await tab.locator('#formula-box-source').fill(String.raw`\frac{`);
    await refuse(422, 'invalid_syntax', 'Missing } at the end.');
    await tab.locator('#formula-box-apply').click();
    await tab.waitForFunction(() => document.getElementById('formula-box-status').textContent.startsWith('Syntax error'));
    assert.equal(await status(), 'Syntax error: Missing } at the end.');
    assert.equal(await tab.locator('#formula-box-source').getAttribute('aria-invalid'), 'true');
    assert.ok(await tab.locator('#formula-box').evaluate((d) => d.open));
    assert.equal(await tab.locator('#formula-box-source').inputValue(), String.raw`\frac{`);
    assert.ok(await tab.locator('#formula-box-apply').isEnabled(), 'a refusal changed nothing, so it can be corrected and applied again');
    await tab.locator('#formula-box-source').fill(String.raw`\frac{a}{b}`);
    assert.equal(await tab.locator('#formula-box-source').getAttribute('aria-invalid'), null, 'typing clears the error');
    await tab.evaluate(() => { respond = async () => ({ revision: 4 }); });
    await tab.locator('#formula-box-apply').click();
    await tab.waitForFunction(() => !document.getElementById('formula-box').open);
    // Each refusal heading the engine can send is shown.
    for (const [reason, heading] of [['unsupported_syntax', 'Not supported'], ['missing_glyph', 'Missing symbol'], ['source_too_large', 'Too long'], ['renderer_output_limit', 'Too large to draw']]) {
      await tab.locator('#formula-insert').click();
      await clickPage(40, 40);
      await tab.locator('#formula-box-source').fill('x');
      await refuse(422, reason, 'detail');
      await tab.locator('#formula-box-apply').click();
      await tab.waitForFunction((h) => document.getElementById('formula-box-status').textContent.startsWith(h), heading);
      await tab.locator('#formula-box-cancel').click();
    }

    // 4. Too long for the engine's 16 KiB limit: Apply never goes out. Size must be valid.
    await tab.locator('#formula-insert').click();
    await clickPage(40, 40);
    await tab.locator('#formula-box-source').fill('x'.repeat(16 * 1024 + 1));
    assert.ok(await tab.locator('#formula-box-apply').isDisabled());
    await tab.locator('#formula-box-source').fill('x');
    await tab.locator('#formula-box-size').fill('0');
    assert.ok(await tab.locator('#formula-box-apply').isDisabled(), 'size below 1 pt');
    await tab.locator('#formula-box-size').fill('18');
    assert.ok(await tab.locator('#formula-box-apply').isEnabled());
    await tab.keyboard.press('Escape');
    assert.equal(await tab.locator('#formula-box').evaluate((d) => d.open), false, 'Escape closes the box');

    // 5. No answer: the edit may have landed. Not sent again; the page is re-read; Apply stays off.
    const before = (await calls('formula.insert')).length;
    await tab.locator('#formula-insert').click();
    await clickPage(40, 40);
    await tab.locator('#formula-box-source').fill('x');
    await tab.evaluate(() => { log.length = 0; respond = async () => { throw new Error('The PDF worker stopped during apply_edit.'); }; });
    await tab.locator('#formula-box-apply').click();
    await tab.waitForFunction(() => /could not be confirmed/.test(document.getElementById('formula-box-status').textContent));
    assert.ok(await tab.locator('#formula-box-apply').isDisabled());
    assert.ok((await tab.evaluate(() => log)).includes('resync'));
    assert.equal((await calls('formula.insert')).length, before + 1);
    await tab.locator('#formula-box-cancel').click();

    // 6. A stale revision (409) re-reads the page and applies against the new revision next time.
    await tab.locator('#formula-insert').click();
    await clickPage(40, 40);
    await tab.locator('#formula-box-source').fill('x');
    await refuse(409, 'stale_revision', 'The document changed.');
    await tab.locator('#formula-box-apply').click();
    await tab.waitForFunction(() => log.includes('staleGeometry'));
    await tab.evaluate(() => { respond = async () => ({ revision: 5 }); });
    await tab.locator('#formula-box-apply').click();
    await tab.waitForFunction(() => !document.getElementById('formula-box').open);
    assert.equal((await calls('formula.insert')).at(-1).expected_revision, 4);

    // 7. Edit: hit-test against list_formulas (bbox is relative to the origin), prefill, formula.replace on its xref.
    const listed = { doc: 'd1', revision: 3, layout: 'L', formulas: [{ page: 0, xref: 7, id: 'fa1', source: String.raw`\sqrt{x}`, display: true, size: 20, x: 40, y: 100, bbox: [0, -3, 30, 10], rect: [40, 90, 70, 103] }] };
    await tab.evaluate((listed) => { respond = async (op) => (op === 'list_formulas' ? listed : { revision: 4 }); }, listed);
    await tab.locator('#formula-edit').click();
    await clickPage(20, 20); // empty page area: formula.replace_pdftex is held back (A4), so the click is explained, not opened
    await tab.waitForFunction(() => toasts.some(([m]) => /typeset by LaTeX is not available/.test(m)));
    assert.equal(await tab.locator('#formula-box').evaluate((d) => d.open), false);
    assert.equal((await calls('formula.replace_pdftex')).length, 0);
    assert.equal(await tab.locator('#formula-edit').getAttribute('aria-pressed'), 'true', 'the tool stays armed after the explanation');
    await clickPage(100, 190); // x 50 pt, y 200-95 = 105 up: inside x 40..70, y 97..110
    assert.equal(await tab.locator('#formula-box-title').textContent(), 'Edit formula');
    assert.equal(await tab.locator('#formula-box-source').inputValue(), String.raw`\sqrt{x}`);
    assert.equal(await tab.locator('#formula-box-display').isChecked(), true);
    assert.equal(await tab.locator('#formula-box-size').inputValue(), '20');
    await tab.locator('#formula-box-source').fill(String.raw`\sqrt{y}`);
    await tab.locator('#formula-box-display').uncheck();
    await tab.locator('#formula-box-apply').click();
    await tab.waitForFunction(() => !document.getElementById('formula-box').open);
    assert.deepEqual((await calls('formula.replace')).at(-1), { doc: 'd1', expected_revision: 3, xref: 7, source: String.raw`\sqrt{y}`, display: false, size: 20 });

    // 8. Unarmed by leaving the Edit workspace; busy editor refuses.
    await tab.locator('#formula-insert').click();
    await tab.evaluate(() => { PDFUI.workspaceChanged('annotate'); });
    assert.equal(await tab.locator('#formula-insert').getAttribute('aria-pressed'), 'false');
    await tab.locator('#formula-insert').click();
    await tab.evaluate(() => { window.blockedBy = 'save or cancel the open editor first'; });
    await clickPage(40, 40);
    assert.equal(await tab.locator('#formula-box').evaluate((d) => d.open), false);
    assert.match(await tab.evaluate(() => toasts.at(-1)[0]), /open editor/);
    await tab.keyboard.press('Escape');
    assert.equal(await tab.locator('#formula-insert').getAttribute('aria-pressed'), 'false', 'Escape disarms the tool');

    // 9. An engine without the kinds blocks both tools and says why (the host layer's data-unsupported convention).
    await boot(['annot.note']);
    for (const id of ['formula-insert', 'formula-edit']) {
      await tab.waitForFunction((id) => document.getElementById(id).dataset.unsupported, id);
      assert.match(await tab.locator(`#${id}`).getAttribute('title'), /formula editing/);
    }
    assert.deepEqual(errors, []);
    console.log('PASS formula tools: helpers, insert, typed refusals, unanswered/stale outcomes, edit hit-test, guards and capability gating');
  } finally { await browser.close(); }
}
main().catch((error) => { console.error(error); process.exitCode = 1; });
