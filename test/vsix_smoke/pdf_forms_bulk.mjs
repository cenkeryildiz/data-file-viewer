#!/usr/bin/env node
// P13-2: node test/vsix_smoke/pdf_forms_bulk.mjs <candidate.vsix> [--only BULK,RADIO,SAVED,FLAT,FILL,UNICODE]
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import { packagedSmoke, near } from './pdf_packaged_editor.mjs';

const NAMES = ['first', 'second', 'net', 'tax', 'total', 'size', 'size']; // fixture widgets in tab (annotation) order
// displayed points (400x300) inside each widget; the duplicate of the radio group sits 12 pt right and down
const AT = { first: [100, 49], net: [260, 139], tax: [260, 169], total: [260, 199], radio: [67, 127], copy: [79, 139] };
const names = doc => doc.widgets.map(w => w.name);
const of = (doc, name) => doc.widgets.filter(w => w.name === name);
const one = (doc, name) => { const w = of(doc, name); assert.equal(w.length, 1, `widget ${name}: ${JSON.stringify(names(doc))}`); return w[0]; };
const sameRect = (a, b, what) => a.forEach((v, i) => near(v, b[i], 0.2, what));
const exportsOf = w => [...(w.opt ?? '').matchAll(/\(([^)]*)\)/g)].map(m => m[1]);

await packagedSmoke(['BULK', 'RADIO', 'SAVED', 'FLAT', 'FILL', 'UNICODE'], 'fixtures/make_forms_bulk_fixtures.py', 'pdf_advanced_read.py', async h => {
  const { $, group, run, until, openDoc, closeDoc, tab, pageReady, edited, rev, read, exportTo } = h;
  const pop = '.form-pop', settings = `${pop} details.form-settings`;
  const close = async () => { if (await $(pop).count()) await $(`${pop} button[aria-label="Close without changing the field (Escape)"]`).click(); };
  const popover = async title => until(`popover ${title}`, async () => (await $(`${pop} .form-title`).count()) && (await $(`${pop} .form-title`).getAttribute('title')) === title);
  const field = async (name, at = AT[name]) => {
    await close(); await pageReady();
    await until(`popover of ${name}`, async () => {
      const box = await $('#page-0').boundingBox();
      await $('#page-0').click({ position: { x: at[0] * box.width / 400, y: at[1] * box.height / 300 }, timeout: 2000 });
      await $(pop).waitFor({ timeout: 2000 });
      return true;
    });
    await popover(name);
  };
  const openSettings = () => $(`${settings} > summary`).click();
  const chosen = text => $(`${settings} .form-row:has(> span:text-is("${text}")) select`);
  const applySettings = async name => { await edited(() => $(`${pop} button[aria-label="Apply the changed settings to this field"]`).click()); await popover(name); };
  const fill = () => edited(() => $(`${pop} button[aria-label="Apply this value to the field"]`).click());
  const open = async (file = 'forms.pdf', name) => {
    const fixture = await openDoc(file, name);
    await tab('edit'); await pageReady();
    await until('form tools', () => $('#field-tools').count());
    return fixture;
  };
  let n = 0;
  const exported = async () => exportTo(`out-${++n}.pdf`);
  const scenario = (id, title, action) => group(id) ? run(`${id} ${title}`, async () => {
    const fixture = await open('forms.pdf', `${id.toLowerCase()}.pdf`);
    try {
      const before = read(fixture.dst);
      assert.deepEqual(names(before), NAMES, 'fixture fields');
      await action(before, fixture);
    } finally { await closeDoc(); } // also checks that the opened file and the source fixture kept their SHA-256
  }) : undefined;

  await scenario('BULK', 'Required and left alignment on two fields, one Undo reverts both', async before => {
    await field('first'); await openSettings();
    await $(`${settings} .form-check`).filter({ hasText: 'Required' }).locator('input').check();
    await chosen('Also apply to').selectOption('second');
    await chosen('Align to this field').selectOption('left');
    await applySettings('first');
    const after = read(await exported());
    assert.deepEqual(names(after), NAMES, 'names or tab order changed');
    for (const name of ['first', 'second']) assert.ok(one(after, name).flags & 2, `${name} is not required`);
    const [a, b] = [one(before, 'second').rect, one(after, 'second').rect];
    sameRect(b, [one(before, 'first').rect[0], a[1], one(before, 'first').rect[0] + a[2] - a[0], a[3]], 'aligned rectangle');
    sameRect(one(after, 'first').rect, one(before, 'first').rect, 'the field aligned to moved');
    for (const name of ['net', 'tax', 'total', 'size']) assert.deepEqual(of(after, name), of(before, name), `${name} changed`);
    await close();
    await edited(() => $('#undo').click());
    assert.ok(await $('#undo').isDisabled(), 'the bulk change took more than one undo step');
    assert.deepEqual(read(await exported()).widgets, before.widgets, 'one undo must revert both fields');
  });

  await scenario('RADIO', 'export values, duplicate, fill both groups independently, reset the copy', async before => {
    await field('size', AT.radio); await openSettings();
    await $(settings).getByLabel('Export for choice 1').fill('S');
    await $(settings).getByLabel('Export for choice 2').fill('L');
    await applySettings('size');
    for (const w of of(read(await exported()), 'size')) assert.deepEqual(exportsOf(w), ['S', 'L'], `/Opt ${w.opt}`);
    await field('size', AT.radio); await openSettings(); // exporting closed the popover
    await edited(() => $(`${pop} button[aria-label="Duplicate this field with an independent name and value"]`).click());
    await popover('size copy 1');
    const choose = async (name, at, label) => { await field(name, at); await $(`${pop} > fieldset.form-radios`).getByRole('radio', { name: label, exact: true }).check(); await fill(); };
    await choose('size', AT.radio, 'S');
    await choose('size copy 1', AT.copy, 'L');
    const filled = read(await exported());
    assert.deepEqual(names(filled), [...NAMES, 'size copy 1', 'size copy 1'], 'names or tab order');
    const chosenState = (doc, name, index) => {
      const group = of(doc, name);
      assert.equal(group.length, 2, `${name} widgets`);
      assert.notEqual(group[index].as, 'Off', `${name} button ${index + 1} is not on`);
      assert.equal(group[1 - index].as, 'Off', `${name} other button`);
      assert.equal(group[index].v, group[index].as, `${name} /V and /AS disagree`);
    };
    chosenState(filled, 'size', 0);
    chosenState(filled, 'size copy 1', 1);
    of(filled, 'size copy 1').forEach((w, i) => {
      assert.deepEqual(exportsOf(w), ['S', 'L'], `copy /Opt ${w.opt}`);
      const [x0, y0, x1, y1] = of(before, 'size')[i].rect;
      sameRect(w.rect, [x0 + 12, y0 + 12, x1 + 12, y1 + 12], `copy widget ${i + 1}`);
      sameRect(of(filled, 'size')[i].rect, [x0, y0, x1, y1], `original widget ${i + 1}`);
    });
    await field('size copy 1', AT.copy);
    await edited(() => $(`${pop} button[aria-label="Put the field back to its default value"]`).click());
    const reset = read(await exported());
    for (const w of of(reset, 'size copy 1')) { assert.equal(w.as, 'Off', 'reset copy /AS'); assert.ok([null, 'Off'].includes(w.v), `reset copy /V ${w.v}`); }
    assert.deepEqual(of(reset, 'size'), of(filled, 'size'), 'resetting the copy changed the original');
  });

  await scenario('SAVED', 'tooltip, format, range and calculation read back; renaming a calculation input is refused', async before => {
    await field('net'); await openSettings();
    await $(`${settings} input[placeholder^="Shown when"]`).fill('Net amount');
    await $(`${settings} input[aria-label="Smallest allowed value"]`).fill('0');
    await $(`${settings} input[aria-label="Largest allowed value"]`).fill('1000');
    await applySettings('net');
    await field('total'); await openSettings();
    await $(`${settings} select[aria-label="Format"]`).selectOption({ label: 'Number, 2 decimals' });
    await $(`${settings} select[aria-label="Calculate as"]`).selectOption('sum');
    await $(`${settings} select[aria-label="Fields to calculate from"]`).selectOption(['net', 'tax']);
    await applySettings('total');
    const shown = async () => {
      await field('total'); await openSettings();
      assert.equal(await $(`${settings} select[aria-label="Format"] option:checked`).innerText(), 'Number, 2 decimals', 'saved format');
      assert.equal(await $(`${settings} select[aria-label="Calculate as"]`).inputValue(), 'sum', 'saved calculation');
      assert.deepEqual(await $(`${settings} select[aria-label="Fields to calculate from"]`).evaluate(s => [...s.selectedOptions].map(o => o.value)), ['net', 'tax'], 'saved calculation inputs');
      await field('net'); await openSettings();
      assert.equal(await $(`${settings} input[placeholder^="Shown when"]`).inputValue(), 'Net amount', 'saved tooltip');
      assert.equal(await $(`${settings} input[aria-label="Smallest allowed value"]`).inputValue(), '0', 'saved minimum');
      assert.equal(await $(`${settings} input[aria-label="Largest allowed value"]`).inputValue(), '1000', 'saved maximum');
      assert.ok((await $(`${settings} .form-note`).allInnerTexts()).includes('Used in calculations for total'), 'dependency note');
    };
    await shown(); // popover reopened in the same session
    await close();
    const saved = await exported();
    assert.equal(one(read(saved), 'net').tip, 'Net amount');
    await closeDoc();
    await open(saved, 'saved-reopened.pdf'); // and again from the exported file
    await shown();

    // ---- a rename that would break the calculation ----
    const kept = await exported(), revision = await rev();
    await field('net'); await openSettings();
    await $(`${settings} input[aria-label="Field name"]`).fill('gross');
    const errors = await h.frame.evaluate(() => window.__errs.length);
    await $(`${pop} button[aria-label="Apply the changed settings to this field"]`).click();
    const refusal = await until('rename refused', () => h.frame.evaluate(i => window.__errs[i] ?? null, errors));
    assert.equal(refusal.code, 'form_dependency', `refusal: ${JSON.stringify(refusal)}`);
    assert.equal(await rev(), revision, 'a refused rename changed the revision');
    await close();
    assert.ok((await fs.readFile(await exported())).equals(await fs.readFile(kept)), 'a refused rename changed the document');

    // ---- the saved calculation still computes ----
    for (const [name, value] of [['net', '10'], ['tax', '2.5']]) {
      await field(name);
      await $(`${pop} > input[type=text]`).fill(value); await fill();
    }
    const done = read(await exported());
    assert.equal(Number(one(done, 'total').v), 12.5, `total ${one(done, 'total').v}`);
    assert.deepEqual(names(done), NAMES, 'names or tab order changed');
    done.widgets.forEach((w, i) => sameRect(w.rect, before.widgets[i].rect, `${w.name} rectangle`));
  });

  await scenario('FLAT', 'fill, make a completed copy, export and reopen', async () => {
    await field('first'); await $(`${pop} > input[type=text]`).fill('Alpha value'); await fill();
    await field('size', AT.radio); await $(`${pop} > fieldset.form-radios`).getByRole('radio', { name: 'Small', exact: true }).check(); await fill();
    await field('first');
    await $(`${pop} button[aria-label^="Turn every field in the document into fixed page content"]`).click();
    await edited(() => h.answerModal('Make copy'));
    const out = await exported(), flat = read(out);
    assert.equal(flat.widgets.length, 0, `fields left: ${JSON.stringify(names(flat))}`);
    assert.ok(flat.text.includes('Alpha value'), `the value is not page text: ${JSON.stringify(flat.text)}`);
    await closeDoc();
    await open(out, 'flat-reopened.pdf');
    const again = read(await exported());
    assert.equal(again.widgets.length, 0, 'fields came back after reopen');
    assert.equal(again.text, flat.text);
  });

  // ---- DR-27: fill and save single and bulk fields, multi-line and non-ASCII; values, rendering and untouched fields ----
  const NOTE_AT = { memo: [140, 80], line: [140, 149], keep: [140, 189] };
  const lines = v => String(v).replace(/\r\n?/g, '\n');
  const flat = v => lines(v).replace(/\s+/g, ' ').trim();
  const holds = (doc, wanted, what) => {
    assert.deepEqual(names(doc), Object.keys(NOTE_AT), `${what}: names or tab order`);
    for (const [name, value] of Object.entries(wanted)) {
      const w = one(doc, name);
      assert.equal(lines(w.value), value, `${what}: value of ${name}`);
      assert.equal(flat(w.drawn), flat(value), `${what}: ${name} renders other text`);
    }
  };
  const type = async (name, value) => {
    await field(name, NOTE_AT[name]);
    await $(`${pop} > ${name === 'memo' ? 'textarea' : 'input[type=text]'}`).fill(value);
    await fill();
  };
  const fillAndSave = (id, title, memo, line) => group(id) ? run(`${id} ${title}`, async () => {
    const fixture = await open('notes.pdf', `${id.toLowerCase()}.pdf`);
    let saved, before;
    try {
      before = read(fixture.dst);
      holds(before, { memo: '', line: '', keep: 'Kept value' }, 'fixture');
      await type('memo', memo);
      await type('line', line);
      holds(read(await exported()), { memo, line, keep: 'Kept value' }, 'single fills');
      await field('line', NOTE_AT.line); await openSettings();
      await $(`${settings} .form-check`).filter({ hasText: 'Required' }).locator('input').check();
      await chosen('Also apply to').selectOption('memo');
      await applySettings('line');
      saved = await exported();
    } finally { await closeDoc(); }
    const after = read(saved);
    holds(after, { memo, line, keep: 'Kept value' }, 'bulk setting');
    for (const name of ['memo', 'line']) assert.ok(one(after, name).flags & 2, `${name} is not required`);
    assert.ok(one(after, 'memo').flags & 4096, 'memo is no longer multi-line');
    assert.deepEqual(one(after, 'keep'), one(before, 'keep'), 'the untouched field changed');
    await open(saved, `${id.toLowerCase()}-reopened.pdf`);
    try {
      for (const [name, value] of [['memo', memo], ['line', line], ['keep', 'Kept value']]) {
        await field(name, NOTE_AT[name]);
        assert.equal(lines(await $(`${pop} > ${name === 'memo' ? 'textarea' : 'input[type=text]'}`).inputValue()), value, `reopened popover of ${name}`);
      }
      await close();
      holds(read(await exported()), { memo, line, keep: 'Kept value' }, 'reopened and saved again');
    } finally { await closeDoc(); }
  }) : undefined;

  await fillAndSave('FILL', 'multi-line and Western European text', 'First line — “quoted”\nSecond line ½ é\nThird line ñ ß', 'Ærø café €5');
  // Turkish letters are outside WinAnsi, which the fields' Helvetica cannot draw: kept apart so that FILL still says what works
  await fillAndSave('UNICODE', 'Turkish text outside WinAnsi', 'Şişli ağaç\nİkinci satır', 'Iğdır ışık');
});
