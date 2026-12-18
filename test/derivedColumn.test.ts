import assert from 'node:assert/strict';
import test from 'node:test';
import { derivedColumnSql } from '../src/derivedColumn';
import { validateQueryMessage } from '../src/queryMessages';
import { QueryPicker, MAX_PICKER_DRAFTS } from '../src/features/data';

test('calculated SQL places one quoted column immediately after the selected one', () => {
  assert.equal(derivedColumnSql('select price, quantity from sales;', ['price', 'quantity'], 0, 'gross "value"', 'price * quantity'),
    'SELECT\n  "price",\n  (\nprice * quantity\n) AS "gross ""value""",\n  "quantity"\nFROM (\nselect price, quantity from sales\n) AS "__dfv_source";');
  assert.match(derivedColumnSql('select a from t', ['a'], 0, 'next', 'lag(a) over (order by a)'), /lag\(a\)/);
});
test('malformed, ambiguous or destructive formulas cannot generate a query', () => {
  for (const expression of ['', 'a; drop table t', '1); delete from t; --'])
    assert.throws(() => derivedColumnSql('select a from t', ['a'], 0, 'new', expression));
  assert.throws(() => derivedColumnSql('select a from t', ['a'], 0, 'A', 'a+1'));
  assert.throws(() => derivedColumnSql('select a,a from t', ['a','a'], 0, 'new', 'a+1'));
  assert.throws(() => derivedColumnSql('select a from t', ['a'], -1, 'new', 'a+1'));
  assert.throws(() => derivedColumnSql('delete from t', ['a'], 0, 'new', 'a+1'));
});
test('generated SQL keeps displaced drafts and refuses to overwrite a full restore stack', () => {
  const picker = new QueryPicker();
  for (let i = 0; i < MAX_PICKER_DRAFTS; i++) assert.equal(picker.keepDraft(`select ${i}`), true);
  assert.equal(picker.keepDraft('unique unrun draft'), false);
  for (let i = MAX_PICKER_DRAFTS-1; i >= 0; i--) assert.equal(picker.restoreDraft(), `select ${i}`);
  assert.equal(picker.restoreDraft(), undefined);
});

test('picking table after table replaces the untouched pick SQL instead of filling the restore stack', () => {
  const picker = new QueryPicker();
  const target = { id: 't', name: 't', generation: 0 } as never;
  let editor = 'select my own work';
  for (let i = 0; i <= MAX_PICKER_DRAFTS + 2; i++) {
    picker.noteRequest('queryTargetSql', i + 1, 0);
    assert.equal(picker.acceptSqlDraft({ target, sql: `pick ${i}`, requestId: i + 1 }, editor, 0), 'accepted');
    editor = `pick ${i}`;
  }
  assert.equal(picker.restoreDraft(), 'select my own work');
  assert.equal(picker.hasDrafts, false);
});

test('calculated-column messages require a current token and bounded column position', () => {
  validateQueryMessage({ command: 'deriveColumn', token: 1, after: 0 });
  for (const [token, after] of [[0, 0], [1, -1], [1, 16384], [1, 0.5]])
    assert.throws(() => validateQueryMessage({ command: 'deriveColumn', token, after }));
});
