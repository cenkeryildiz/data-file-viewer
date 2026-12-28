import vscodeStub, { recorded, resetVscodeStub } from './stress/stubs/vscode';
import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { mkdtemp, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { DuckDBEditorProvider } from '../src/duckdbEditorProvider';
import { DuckDbFile } from '../src/duckdbConnection';
import { ViewerFile } from '../src/viewerFile';
import { nativeBackend, nativeCsvBackend, NativeCsvDocument, nativeDisplayValue } from '../src/backend/nativeDocument';
import { NativeError } from '../src/backend/native';
import { xlsxFile } from './stress/generators/_write';
import type { BackendFactory } from '../src/backend/types';

const worker = process.env.DFV_TABLE_WORKER ?? join(process.cwd(), 'native/target-duck/debug/dfv-table');

test('real native provider captures exact range pages and refuses stale, unordered and changed-source ranges', { skip: !existsSync(worker), timeout: 30000 }, async () => {
  resetVscodeStub();
  let clipboard = '';
  const previousEnv = (vscodeStub as any).env;
  const previousInput = (vscodeStub.window as any).showInputBox;
  (vscodeStub as any).env = { clipboard: { async writeText(text: string) { clipboard = text; } } };
  const dir = await mkdtemp(join(tmpdir(), 'dfv-native-range-'));
  const source = join(dir, 'rows.csv');
  const original = Array.from({ length: 251 }, (_, r) => Array.from({ length: 28 }, (_, c) => r ? String(r * 100 + c) : `c${c}`).join(',')).join('\n') + '\n';
  await writeFile(source, original);
  const backend = nativeBackend({ executable: worker, env: { ...process.env, DFV_TABLE_STATE_DIR: join(dir, 'state') } });
  const provider = new DuckDBEditorProvider({ extensionUri: vscodeStub.Uri.file(process.cwd()) } as any, backend);
  const document = await provider.openCustomDocument(vscodeStub.Uri.file(source) as any);
  const messages: Record<string, any>[] = [];
  let receive!: (message: unknown) => Promise<void>;
  const webview = { cspSource: 'vscode-resource:', html: '', options: {}, asWebviewUri: (u: unknown) => u,
    onDidReceiveMessage(fn: typeof receive) { receive = fn; return { dispose() {} }; },
    async postMessage(message: Record<string, any>) { messages.push(message); return true; } };
  let requestId = 0;
  const send = (message: Record<string, unknown>) => receive({ ...message, requestId: ++requestId });
  const last = (command: string) => messages.filter(message => message.command === command).at(-1)!;
  try {
    await provider.resolveCustomEditor(document, { webview, onDidDispose: () => ({ dispose() {} }) } as any);
    await send({ command: 'runQuery', sql: 'SELECT * FROM rows ORDER BY c0' });
    const token = last('queryResult').rangeContext.token;
    const answers = ['twice', 'c0 * 2'];
    (vscodeStub.window as any).showInputBox = async () => answers.shift();
    await send({ command: 'deriveColumn', token, after: 0 });
    const derived = last('derivedColumnSql');
    assert.equal(derived.token, token);
    const computed = await document.file.runQuery(derived.sql, 300);
    assert.deepEqual(computed.columns.slice(0, 3), ['c0', 'twice', 'c1']);
    assert.deepEqual(computed.rows[0].slice(0, 3), ['100', '200', '101']);
    assert.equal(await readFile(source, 'utf8'), original);
    const drafts = messages.filter(message => message.command === 'derivedColumnSql').length;
    await send({ command: 'deriveColumn', token: token + 1, after: 0 });
    assert.equal(messages.filter(message => message.command === 'derivedColumnSql').length, drafts);
    // Cancelling either prompt leaves the current query and source untouched.
    (vscodeStub.window as any).showInputBox = async () => undefined;
    await send({ command: 'deriveColumn', token, after: 0 });
    assert.equal(messages.filter(message => message.command === 'derivedColumnSql').length, drafts);
    await send({ command: 'copyResultLatex', token });
    assert.match(clipboard, /\\begin\{tabular\}/);
    assert.match(clipboard, /25,027/);
    const copied = clipboard;
    await send({ command: 'copyResultLatex', token: token + 1 });
    assert.equal(clipboard, copied, 'stale copy must leave the clipboard untouched');
    await send({ command: 'queryRange', token, range: 'Z2:AB205' });
    let page = last('queryRangeResult');
    assert.equal(page.error, undefined); assert.equal(page.rows.length, 100);
    assert.deepEqual(page.columns, ['c25', 'c26', 'c27']);
    assert.deepEqual(page.rows[0], ['225', '226', '227']);
    const sql = page.sql;
    await send({ command: 'queryRange', token, range: 'Z2:AB205', offset: 200 });
    page = last('queryRangeResult');
    assert.equal(page.rows.length, 4); assert.deepEqual(page.rows.at(-1), ['20525', '20526', '20527']);
    const independentlyRun = await document.file.runQuery(sql, 300);
    assert.equal(independentlyRun.rows.length, 204); assert.deepEqual(independentlyRun.rows[0], ['225', '226', '227']);
    assert.deepEqual(independentlyRun.rows.at(-1), page.rows.at(-1));
    await send({ command: 'queryRange', token, range: 'Z2:AC205' }); assert.match(last('queryRangeResult').error, /exceeds/);
    await send({ command: 'sortQuery', column: 'c0', direction: 'desc' });
    await send({ command: 'queryRange', token, range: 'A1:B2' }); assert.match(last('queryRangeResult').error, /changed/);
    await send({ command: 'runQuery', sql: 'SELECT * FROM rows' });
    await send({ command: 'queryRange', token: last('queryResult').rangeContext.token, range: 'A1:B2' });
    assert.match(last('queryRangeResult').error, /ORDER BY/);
    await send({ command: 'runQuery', sql: 'SELECT * FROM rows ORDER BY c0' });
    const fresh = last('queryResult').rangeContext.token;
    await send({ command: 'queryRange', token, range: 'A1:B2' }); assert.match(last('queryRangeResult').error, /changed/);
    // A stale request does not resurrect its cache; re-run before the external-write check.
    await send({ command: 'runQuery', sql: 'SELECT * FROM rows ORDER BY c0' });
    const beforeWrite = last('queryResult').rangeContext.token;
    assert.ok(beforeWrite > fresh);
    assert.equal(await readFile(source, 'utf8'), original);
    await writeFile(source, original + '\n');
    const changedAnswers = ['changed', 'c0 + 1'];
    (vscodeStub.window as any).showInputBox = async () => changedAnswers.shift();
    await send({ command: 'deriveColumn', token: beforeWrite, after: 0 });
    assert.equal(messages.filter(message => message.command === 'derivedColumnSql').length, drafts);
    await send({ command: 'copyResultLatex', token: beforeWrite });
    assert.equal(clipboard, copied, 'changed source must leave the clipboard untouched');
    await send({ command: 'queryRange', token: beforeWrite, range: 'A1:B2' }); assert.match(last('queryRangeResult').error, /changed/);
    assert.equal(await readFile(source, 'utf8'), original + '\n');
  } finally {
    (vscodeStub as any).env = previousEnv;
    (vscodeStub.window as any).showInputBox = previousInput;
    const file = document.file;
    document.dispose();
    if (file instanceof NativeCsvDocument) await file.close();
    else await (file as any).close?.();
    await rm(dir, { recursive: true, force: true });
  }
});

/** A provider on the real worker with one open document; `send` plays the webview. */
async function mount(name: string, write: (path: string) => void | Promise<unknown>) {
  resetVscodeStub();
  const dir = await mkdtemp(join(tmpdir(), 'dfv-native-host-')), source = join(dir, name);
  await write(source);
  const backend = nativeBackend({ executable: worker, env: { ...process.env, DFV_TABLE_STATE_DIR: join(dir, 'state') } });
  const provider = new DuckDBEditorProvider({ extensionUri: vscodeStub.Uri.file(process.cwd()) } as any, backend);
  const document = await provider.openCustomDocument(vscodeStub.Uri.file(source) as any);
  const messages: Record<string, any>[] = [];
  let receive!: (message: unknown) => Promise<void>;
  const webview = { cspSource: 'vscode-resource:', html: '', options: {}, asWebviewUri: (u: unknown) => u,
    onDidReceiveMessage(fn: typeof receive) { receive = fn; return { dispose() {} }; },
    async postMessage(message: Record<string, any>) { messages.push(message); return true; } };
  await provider.resolveCustomEditor(document, { webview, onDidDispose: () => ({ dispose() {} }) } as any);
  let requestId = 0;
  const window = vscodeStub.window as any, saved = { input: window.showInputBox, info: window.showInformationMessage };
  return {
    dir, source, document, messages, window,
    send: (message: Record<string, unknown>) => receive({ ...message, requestId: ++requestId }),
    last: (command: string) => messages.filter(message => message.command === command).at(-1)!,
    said: (text: RegExp) => recorded.messages.some(m => text.test(m.text)),
    async close() {
      window.showInputBox = saved.input; window.showInformationMessage = saved.info;
      document.dispose();
      await document.session.close();
      await rm(dir, { recursive: true, force: true });
    },
  };
}
type Mounted = Awaited<ReturnType<typeof mount>>;
/** The whole ƒ+ flow on the current result: prompts, generated SQL, Run. */
async function addColumn(h: Mounted, base: string, name: string, expression: string) {
  await h.send({ command: 'runQuery', sql: base });
  const answers = [name, expression];
  h.window.showInputBox = async () => answers.shift();
  await h.send({ command: 'deriveColumn', token: h.last('queryResult').rangeContext.token, after: 0 });
  await h.send({ command: 'runQuery', sql: h.last('derivedColumnSql').sql });
}
const nativeHost = { skip: !existsSync(worker), timeout: 60000 };

test('calculated column info lists permitted live functions and restores the draft', nativeHost, async () => {
  const h = await mount('rows.csv', path => writeFile(path, 'id,price\n1,2\n2,3\n'));
  const originalInput = h.window.createInputBox, originalPicker = h.window.showQuickPick;
  let prompts = 0, listed = false;
  try {
    await h.send({ command: 'runQuery', sql: 'SELECT * FROM rows' });
    h.window.showInputBox = async () => 'twice';
    h.window.createInputBox = () => {
      let accept: () => void, help: (button: unknown) => void;
      const input = {
        value: '', buttons: [] as {tooltip: string}[],
        onDidAccept: (fn: () => void) => { accept = fn; },
        onDidHide: () => {},
        onDidTriggerButton: (fn: (button: unknown) => void) => { help = fn; },
        show() {
          if (++prompts === 1) {
            assert.match(input.buttons[0].tooltip, /functions/);
            input.value = 'price * ';
            help(input.buttons[0]);
          } else {
            assert.equal(input.value, 'price * ');
            input.value += '2';
            accept();
          }
        },
        dispose() {},
      };
      return input;
    };
    h.window.showQuickPick = async (items: {label: string}[]) => {
      assert.ok(items.some(item => item.label.startsWith('covar_samp(')));
      assert.ok(!items.some(item => item.label.startsWith('read_csv(')));
      listed = true;
      return undefined;
    };
    await h.send({ command: 'deriveColumn', token: h.last('queryResult').rangeContext.token, after: 0 });
    assert.ok(listed);
    assert.equal(prompts, 2);
    await h.send({ command: 'runQuery', sql: h.last('derivedColumnSql').sql });
    assert.deepEqual(h.last('queryResult').columns, ['id', 'twice', 'price']);
    assert.deepEqual(h.last('queryResult').rows.map((row: unknown[]) => String(row[1])), ['4', '6']);
  } finally {
    h.window.createInputBox = originalInput;
    h.window.showQuickPick = originalPicker;
    await h.close();
  }
});

test('B6 host: editing off keeps calculated columns out of the file, and says they are deleted', nativeHost, async () => {
  const csv = 'id,price\n1,2\n2,3\n';
  const h = await mount('rows.csv', path => writeFile(path, csv));
  try {
    await addColumn(h, 'SELECT * FROM rows', 'twice', 'price * 2');
    assert.deepEqual(h.last('queryResult').columns, ['id', 'twice', 'price']);
    assert.ok(h.said(/"twice" exists only in this result\. Editing is off \(Safe Mode\)\. They will not be saved and are deleted/));
    assert.ok(h.said(/Calculated columns "twice" are only in this result\. Editing is off/));
    await h.send({ command: 'runQuery', sql: 'SELECT id FROM rows' });
    assert.ok(h.said(/calculated columns "twice" were not saved and have been deleted/));
    assert.equal(await readFile(h.source, 'utf8'), csv);
  } finally { await h.close(); }
});

test('B6 host: editing on saves a whole-table column only after the prompt is accepted, with a backup; a filtered result refuses', nativeHost, async () => {
  const csv = 'id,price\n1,2\n2,3\n';
  const h = await mount('rows.csv', path => writeFile(path, csv));
  try {
    await h.send({ command: 'toggleSafeMode', safeMode: false, backupBeforeWrite: true, checkForChanges: false });
    assert.equal(h.document.safeMode, false);
    await addColumn(h, 'SELECT * FROM rows WHERE id = 1', 'k', '1');
    assert.ok(h.said(/Only a column added to a whole table .* maps 1:1/));
    assert.equal(await readFile(h.source, 'utf8'), csv, 'a filtered result is never offered for saving');
    // Offered but not accepted: nothing is written.
    await addColumn(h, 'SELECT * FROM rows', 'twice', 'price * 2');
    assert.ok(h.said(/Save calculated columns "twice" into rows\.csv\?/));
    assert.equal(await readFile(h.source, 'utf8'), csv);
    let saved!: () => void;
    const done = new Promise<void>(resolve => { saved = resolve; });
    h.window.showInformationMessage = async (text: string, ...items: string[]) => {
      recorded.messages.push({ level: 'info', text, items });
      if (/were saved into the file/.test(text)) saved();
      return items.includes('Save into file') ? 'Save into file' : undefined;
    };
    h.window.showErrorMessage = async (text: string) => { recorded.messages.push({ level: 'error', text, items: [] }); saved(); };
    await addColumn(h, 'SELECT * FROM rows', 'twice', 'price * 2');
    await done;
    assert.deepEqual(recorded.messages.filter(m => m.level === 'error'), []);
    assert.deepEqual((await readFile(h.source, 'utf8')).trim().split('\n').map(line => line.split(',').length), [3, 3, 3]);
    assert.deepEqual((await h.document.file.runQuery('SELECT id, price, twice FROM rows ORDER BY id')).rows.map(r => r.map(String)), [['1', '2', '4'], ['2', '3', '6']]);
    const backups = (await readdir(h.dir)).filter(name => name !== 'rows.csv' && name !== 'state');
    assert.ok(backups.length > 0, 'a backup of the original exists');
    assert.ok((await Promise.all(backups.map(name => readFile(join(h.dir, name), 'utf8')))).includes(csv));
  } finally { await h.close(); }
});

test('B6 host: a workbook refuses saved calculated columns and stays byte-identical', nativeHost, async () => {
  const h = await mount('book.xlsx', path => xlsxFile(path, [{ name: 'Data', rows: [['id', 'v'], [1, 2], [3, 4]] }]));
  try {
    const before = await readFile(h.source);
    await h.send({ command: 'toggleSafeMode', safeMode: false, backupBeforeWrite: false, checkForChanges: false });
    await addColumn(h, 'SELECT * FROM "Data"', 'k', '1');
    assert.ok(h.said(/can be saved into CSV, Parquet, Arrow and Feather files only/));
    assert.ok(!h.said(/Save calculated columns/));
    assert.deepEqual(await readFile(h.source), before);
  } finally { await h.close(); }
});

test('B5 host: an oversized result refuses to copy as LaTeX, names the size and leaves the clipboard alone', nativeHost, async () => {
  const h = await mount('rows.csv', path => writeFile(path, 'id\n' + Array.from({ length: 501 }, (_, i) => i).join('\n') + '\n'));
  const env = (vscodeStub as any).env;
  let clipboard = 'untouched';
  (vscodeStub as any).env = { clipboard: { async writeText(text: string) { clipboard = text; } } };
  try {
    await h.send({ command: 'runQuery', sql: 'SELECT * FROM rows' });
    await h.send({ command: 'copyResultLatex', token: h.last('queryResult').rangeContext.token });
    assert.ok(h.said(/501 rows/));
    assert.equal(clipboard, 'untouched');
    assert.equal(h.last('copyResultLatexResult').success, false);
  } finally { (vscodeStub as any).env = env; await h.close(); }
});

test('G1 host: a held result serves its own windows and refuses a replaced or unknown token', nativeHost, async () => {
  const h = await mount('rows.csv', path => writeFile(path, 'id\n' + Array.from({ length: 150_000 }, (_, i) => i).join('\n') + '\n'));
  try {
    await h.send({ command: 'runQuery', sql: 'SELECT id FROM rows ORDER BY id' });
    const { windowed } = h.last('queryResult');
    assert.equal(windowed.rows, 150_000);
    await h.send({ command: 'resultWindow', token: windowed.token, offset: 149_000 });
    assert.equal(h.last('resultWindowRows').rows.at(-1)[0], '149999');
    const served = h.messages.filter(m => m.command === 'resultWindowRows').length;
    await h.send({ command: 'resultWindow', token: windowed.token + 1, offset: 0 });
    assert.match(h.last('resultWindowError').message, /no longer held/);
    await h.send({ command: 'runQuery', sql: 'SELECT id FROM rows ORDER BY id DESC' });
    await h.send({ command: 'resultWindow', token: windowed.token, offset: 1000 });
    assert.equal(h.last('resultWindowError').offset, 1000);
    assert.equal(h.messages.filter(m => m.command === 'resultWindowRows').length, served, 'a stale window is never served');
  } finally { await h.close(); }
});

test('native values reach the grid without rounding or losing temporal precision', () => {
  assert.equal(nativeDisplayValue(9007199254740993n), '9007199254740993');
  assert.equal(nativeDisplayValue(42n), '42');
  assert.equal(JSON.stringify([NaN, Infinity, -Infinity, -0].map(nativeDisplayValue)), '["NaN","Infinity","-Infinity","-0"]');
  assert.equal(nativeDisplayValue({ kind: 'decimal', text: '12345678901234567890.1234', precision: 24, scale: 4 }), '12345678901234567890.1234');
  assert.equal(nativeDisplayValue({ kind: 'timestamp', value: -1n, unit: 'us', tz: null }), '1969-12-31 23:59:59.999999');
  assert.equal(nativeDisplayValue({ kind: 'timestamp', value: 123456789n, unit: 'ns', tz: 'UTC' }), '1970-01-01 00:00:00.123456789+00');
  assert.equal(nativeDisplayValue({ kind: 'time', value: 1234567n, unit: 'us' }), '00:00:01.234567');
  assert.equal(nativeDisplayValue({ kind: 'date', days: -1 }), '1969-12-31');
  assert.equal(nativeDisplayValue(Buffer.from([0, 255])), '\\x00ff');
  assert.equal(nativeDisplayValue({ kind: 'date', days: 2147483647 }), 'infinity');
  assert.equal(nativeDisplayValue({ kind: 'date', days: -2147483647 }), '-infinity');
  assert.equal(nativeDisplayValue({ kind: 'timestamp', value: 9223372036854775807n, unit: 'us', tz: 'UTC' }), 'infinity');
  assert.equal(nativeDisplayValue({ kind: 'timestamp', value: -9223372036854775807n, unit: 'ns', tz: null }), '-infinity');
});

test('native CSV factory refuses unsupported formats and explicit locale before opening a worker', async () => {
  const backend = nativeCsvBackend({ executable: '/must-not-launch' });
  for (const [name, options] of [['book.xlsx', {}], ['rows.csv', { numberLocale: 'eu' }]] as const)
    await assert.rejects(backend.open(name, undefined, options), (e: unknown) => e instanceof NativeError && e.code === 'unsupported');
});

test('nested wire values keep the grid shape and exact leaves, including reserved field names', () => {
  const value = nativeDisplayValue({ kind: 'struct', fields: [
    ['list', { kind: 'list', items: [9007199254740993n, null, { kind: 'decimal', text: '1.50', precision: 3, scale: 2 }] }],
    ['map', { kind: 'map', entries: [[7n, { kind: 'list', items: [Infinity, Buffer.from([0, 255])] }]] }],
    ['__proto__', { kind: 'struct', fields: [['polluted', true]] }],
  ] }) as Record<string, unknown>;
  assert.equal(Object.getPrototypeOf(value), Object.prototype);
  assert.equal(({} as any).polluted, undefined);
  assert.equal(JSON.stringify(value), '{"list":["9007199254740993",null,"1.50"],"map":[{"key":"7","value":["Infinity","\\\\x00ff"]}],"__proto__":{"polluted":true}}');
});

test('real native CSV provider shows exact SQL rows and preserves its factory across cancel and refresh', { skip: !existsSync(worker), timeout: 30000 }, async t => {
  let phase = 'opening';
  t.after(() => { if (t.signal.aborted) t.diagnostic(`Native provider timed out while ${phase}`); });
  resetVscodeStub();
  const dir = await mkdtemp(join(tmpdir(), 'dfv-native-provider-')), source = join(dir, 'rows.csv');
  const original = 'id,name\n1,alpha\n2,beta\n'; await writeFile(source, original);
  const files: NativeCsvDocument[] = [], native = nativeCsvBackend({ executable: worker });
  const backend: BackendFactory = { async open(...args) { const file = await native.open(...args); assert.ok(file instanceof NativeCsvDocument); files.push(file); return file; } };
  const provider = new DuckDBEditorProvider({ extensionUri: vscodeStub.Uri.file(process.cwd()) } as any, backend);
  const legacyOpen = ViewerFile.open, rawOpen = DuckDbFile.open;
  ViewerFile.open = async () => { throw Error('Unexpected reference backend'); };
  DuckDbFile.open = async () => { throw Error('Unexpected Node processing'); };
  const posted: Record<string, any>[] = []; let receive!: (m: unknown) => Promise<void>;
  let document: Awaited<ReturnType<typeof provider.openCustomDocument>> | undefined;
  try {
    document = await provider.openCustomDocument(vscodeStub.Uri.file(source) as any);
    assert.equal(document.file.getSheetPreparation('rows'), undefined);
    assert.deepEqual(document.file.listSheetPreparation(), []);
    assert.equal(await document.file.retrySheetPreparation('rows'), undefined);
    const metrics = document.file.getPreparationMetrics();
    assert.equal(metrics.cachedObjects, 0);
    assert.equal(metrics.detectorCalls, 0);
    metrics.phases.detection = { count: 1, totalMs: 1, maxMs: 1, lastMs: 1 };
    assert.deepEqual(document.file.getPreparationMetrics().phases, {});
    const webview = { cspSource: 'vscode-resource:', html: '', options: {}, asWebviewUri: (u: unknown) => u,
      onDidReceiveMessage(fn: typeof receive) { receive = fn; return { dispose() {} }; },
      async postMessage(message: Record<string, any>) { JSON.stringify(message); posted.push(message); return true; } };
    await provider.resolveCustomEditor(document, { webview, onDidDispose: () => ({ dispose() {} }) } as any);
    phase = 'reading catalog and exact values';
    let requestId = 0; const send = (m: Record<string, unknown>) => receive({ ...m, requestId: ++requestId });
    await send({ command: 'ready' }); assert.deepEqual(posted.find(m => m.command === 'tables')?.tables, ['rows']);
    await send({ command: 'queryCatalog' });
    const catalog = posted.filter(m => m.command === 'queryCatalog').at(-1)!;
    await send({ command: 'queryTarget', targetId: catalog.targets[0].id, generation: catalog.generation });
    assert.deepEqual(posted.filter(m => m.command === 'queryTargetDetails').at(-1)?.columns, [{ name: 'id', type: 'BIGINT' }, { name: 'name', type: 'VARCHAR' }]);
    await send({ command: 'runQuery', sql: "select name, 9007199254740993::BIGINT as exact, 12345678901234567890.1234::DECIMAL(24,4) as dec, 'NaN'::DOUBLE as not_a_number, 'Infinity'::DOUBLE as positive_inf, '-Infinity'::DOUBLE as negative_inf, '-0'::DOUBLE as negative_zero from rows order by id" });
    const result = posted.filter(m => m.command === 'queryResult').at(-1)!;
    assert.deepEqual(result.rows, [['alpha', '9007199254740993', '12345678901234567890.1234', 'NaN', 'Infinity', '-Infinity', '-0'], ['beta', '9007199254740993', '12345678901234567890.1234', 'NaN', 'Infinity', '-Infinity', '-0']]);
    assert.equal(result.editable, false); assert.deepEqual(result.columnStatsKind, ['other', 'numeric', 'numeric', 'numeric', 'numeric', 'numeric', 'numeric']);
    assert.equal(await readFile(source, 'utf8'), original);
    const before = posted.length;
    phase = 'cancelling the running query';
    const long = send({ command: 'runQuery', sql: 'select sum(a.range * b.range) from range(100000) a, range(100000) b' });
    await new Promise(resolve => setTimeout(resolve, 40)); await send({ command: 'cancelQuery' }); await long;
    assert.equal(posted.slice(before).filter(m => m.command === 'queryResult').length, 0);
    phase = 'reading after cancellation';
    await send({ command: 'runQuery', sql: 'select name from rows order by id' });
    const external = 'id,name\n1,delta\n2,gamma\n'; await writeFile(source, external);
    phase = 'enabling live refresh';
    await send({ command: 'toggleLiveRefresh', enabled: true, intervalMs: 600000 });
    phase = 'disabling live refresh';
    await send({ command: 'toggleLiveRefresh', enabled: false });
    assert.equal(files.length, 3); assert.ok(files.every(file => file instanceof NativeCsvDocument));
    await send({ command: 'runQuery', sql: 'select name from rows order by id' });
    assert.deepEqual(posted.filter(m => m.command === 'queryResult').at(-1)?.rows, [['delta'], ['gamma']]);
    assert.equal(await readFile(source, 'utf8'), external);
    assert.ok(!recorded.messages.some(m => /Unexpected/.test(m.text)));
  } finally {
    phase = 'closing workers';
    document?.dispose(); await Promise.all(files.map(file => file.close()));
    ViewerFile.open = legacyOpen; DuckDbFile.open = rawOpen;
    await rm(dir, { recursive: true, force: true }); resetVscodeStub();
  }
});

test('Copy as LaTeX of a worksheet range brings the table headers, also for rows below the preview', nativeHost, async () => {
  const h = await mount('book.xlsx', path => xlsxFile(path, [{ name: 'Data', rows: [['id', 'v', 'w'], ...Array.from({ length: 150 }, (_, i) => [i + 1, i * 2, i * 3])] }]));
  const env = (vscodeStub as any).env;
  let clipboard = '';
  (vscodeStub as any).env = { clipboard: { async writeText(text: string) { clipboard = text; } } };
  try {
    await h.send({ command: 'runQuery', sql: 'SELECT * FROM "Data" LIMIT 100', sheetPreview: 'Data', selectionSeq: 1 });
    const token = h.last('queryResult').rangeContext.token;
    await h.send({ command: 'copyResultLatex', token, range: 'B120:C121' });
    assert.equal(h.last('copyResultLatexResult').success, true);
    assert.deepEqual(clipboard.split('\n').filter(l => l.endsWith('\\\\')), ['v & w \\\\', '236 & 354 \\\\', '238 & 357 \\\\']);
    await h.send({ command: 'copyResultLatex', token, range: 'A1:B2' });
    assert.deepEqual(clipboard.split('\n').filter(l => l.endsWith('\\\\')), ['id & v \\\\', '1 & 0 \\\\']);
    const before = clipboard;
    await h.send({ command: 'copyResultLatex', token, range: 'nonsense' });
    assert.equal(h.last('copyResultLatexResult').success, false);
    assert.equal(clipboard, before);
  } finally { (vscodeStub as any).env = env; await h.close(); }
});
