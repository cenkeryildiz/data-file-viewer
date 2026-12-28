import vscodeStub from './stress/stubs/vscode';
import assert from 'node:assert/strict';
import test from 'node:test';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import vm from 'node:vm';

// The webview sandbox has no allow-modals, so the viewer's confirm() always answers "no". The provider patches the
// served scripts to ask the host for a real modal instead. No worker needed: html() and the ui.confirm message only.

const stub = vscodeStub as any;
const uri = (path: string) => stub.Uri.file(path) as any;
const bundle = resolve(__dirname, '..', '..', 'media', 'pdf', 'web', 'static'); // compiled test lives in out-test/test
const skip = existsSync(join(bundle, 'viewer.js')) ? false : 'media/pdf bundle not built';

test('cancelled PDF requests stay normal cancellation; real refusals and unknown writes remain errors', { skip }, async () => {
  const source = readFileSync(join(bundle, 'viewer.js'), 'utf8');
  const body = source.slice(source.indexOf('function remember('), source.indexOf('/* A read --'));
  assert.ok(body.includes('async function send('));
  for (const [error, expected] of [
    [{ refused: true, status: 409, code: 'CANCELLED', message: 'Export cancelled.' }, 'AbortError'],
    [{ refused: true, status: 409, code: 'STALE_REVISION', body: { detail: 'Source changed.' } }, 'STALE_REVISION'],
    [{ message: 'Connection lost.' }, 'connection_lost'],
  ] as const) {
    const state: any = {};
    const context = { S: state, requestId: () => 'request-1', perfRequest: () => ({}), perfAnswered: () => {},
      opKind: () => 'change', resync: () => {}, transport: { request: async () => { throw { ...error }; } } };
    const pending = vm.runInNewContext(body + '\nsend("export_verified", {}, null, {});', context);
    await assert.rejects(pending, (e: any) => expected === 'AbortError'
      ? e.name === 'AbortError' && !e.unanswered
      : e.code === expected && (expected !== 'connection_lost' || e.unanswered === true));
    assert.equal(state.failures?.length ?? 0, expected === 'AbortError' ? 0 : 1);
  }
});

async function setup(staticSrc: string) {
  const dir = mkdtempSync(join(tmpdir(), 'dfv-pdf-confirm-'));
  cpSync(staticSrc, join(dir, 'media', 'pdf', 'web', 'static'), { recursive: true });
  const context = { extensionPath: dir, extensionUri: uri(dir), globalStorageUri: uri(join(dir, 'store')), subscriptions: [] } as any;
  const asked: { text: string; opts: any; items: string[] }[] = [];
  let answer: (items: string[]) => string | undefined = () => undefined;
  const saved = { E: stub.EventEmitter, w: stub.window.showWarningMessage, r: stub.window.registerCustomEditorProvider };
  stub.EventEmitter = class { event = () => ({ dispose() {} }); fire() {} dispose() {} };
  stub.window.showWarningMessage = async (text: string, opts: any, ...items: string[]) => { asked.push({ text, opts, items }); return answer(items); };
  let provider: any;
  stub.window.registerCustomEditorProvider = (_t: string, p: unknown) => { provider = p; return { dispose() {} }; };
  const { PdfEditorProvider } = await import('../src/pdfEditorProvider');
  PdfEditorProvider.register(context);
  const posted: any[] = [];
  const webview = { cspSource: 'csp:', asWebviewUri: (u: any) => u, postMessage: async (m: unknown) => { posted.push(m); return true; } };
  return {
    provider, webview, asked, posted,
    answer: (f: typeof answer) => { answer = f; },
    close: () => { stub.EventEmitter = saved.E; stub.window.showWarningMessage = saved.w; stub.window.registerCustomEditorProvider = saved.r; rmSync(dir, { recursive: true, force: true }); },
  };
}

test('every confirm() call site in the shipped bundle is routed to the host', { skip }, async () => {
  const fx = await setup(bundle);
  try {
    const html: string = fx.provider.html(fx.webview);
    assert.doesNotMatch(html, /(?<![\w$.])confirm\s*\(/, 'no synchronous confirm() is left in the served page');
    assert.equal(html.match(/!await dfvConfirm\(/g)?.length, 7, 'page delete, annotation delete, 2x Export anyway, Restore session, Discard checkpoint, replacement font for one line');
    for (const label of ['Delete', 'Export anyway', 'Restore session', 'Discard']) assert.ok(html.includes(`dfvConfirm('${label}'`), label);
    assert.match(html, /<script nonce="[^"]+">[^]*dfvConfirm/, 'patched scripts are inlined under the CSP nonce');
    const inline = [...html.matchAll(/<script nonce="[^"]+">([^]*?)<\/script>/g)].map(m => m[1]);
    assert.ok(inline.length >= 4);
    for (const code of inline) new vm.Script(code); // patched text must still parse (async arrow, await in async functions)
  } finally { fx.close(); }
});

test('a bundle whose confirm() sites changed refuses to open instead of losing the prompt', { skip }, async () => {
  const fx = await setup(bundle);
  const dir = mkdtempSync(join(tmpdir(), 'dfv-pdf-confirm-bad-'));
  try {
    const { patchedScript } = await import('../src/pdfEditorProvider');
    mkdirSync(dir, { recursive: true });
    const viewer = readFileSync(join(bundle, 'viewer.js'), 'utf8');
    writeFileSync(join(dir, 'viewer.js'), viewer.replace('!confirm(`Delete ${pages.length}', '!window.nothing(`Delete ${pages.length}'));
    assert.throws(() => patchedScript(dir, 'viewer.js'), /PDF viewer bundle changed/);
    writeFileSync(join(dir, 'viewer.js'), viewer);
    writeFileSync(join(dir, 'newfeature.js'), 'if (confirm("sure?")) go();');
    assert.throws(() => patchedScript(dir, 'newfeature.js'), /not in CONFIRM_PATCHES/);
    writeFileSync(join(dir, 'newfeature.js'), 'if (window.confirm("sure?")) go();');
    assert.throws(() => patchedScript(dir, 'newfeature.js'), /not in CONFIRM_PATCHES/);
    writeFileSync(join(dir, 'newfeature.js'), 'const x = confirmExport(y); obj.confirm(z);');
    assert.equal(patchedScript(dir, 'newfeature.js'), undefined);
    assert.equal(patchedScript(dir, 'missing.js'), undefined);
  } finally { rmSync(dir, { recursive: true, force: true }); fx.close(); }
});

test('ui.confirm shows a host modal and only the action button answers yes', async () => {
  const fx = await setup(mkdtempSync(join(tmpdir(), 'dfv-empty-')));
  try {
    const ask = async (id: number, params: any) => {
      await fx.provider.onMessage({}, fx.webview, { type: 'req', id, op: 'ui.confirm', params });
      return fx.posted.filter(m => m.id === id).pop();
    };
    fx.answer(items => items[0]);
    assert.deepEqual(await ask(1, { label: 'Export anyway', message: 'Drafts are not included.' }), { type: 'res', id: 1, value: true });
    assert.deepEqual(fx.asked[0], { text: 'Drafts are not included.', opts: { modal: true }, items: ['Export anyway'] });
    fx.answer(() => undefined); // Cancel / Esc
    assert.equal((await ask(2, { label: 'Delete', message: 'Delete?' })).value, false);
    assert.equal((await ask(3, { label: 'Delete' })).value, false, 'a malformed request is a no');
    assert.equal(fx.asked.length, 2, 'and does not open a dialog');
    stub.window.showWarningMessage = async () => { throw new Error('boom'); };
    assert.equal((await ask(4, { label: 'Delete', message: 'x' })).value, false, 'a failing dialog is a no');
  } finally { fx.close(); }
});

test('the injected shim hides recoveries from the viewer only and carries confirms to the host', { skip }, async () => {
  const fx = await setup(bundle);
  try {
    const html: string = fx.provider.html(fx.webview);
    const shim = [...html.matchAll(/<script nonce="[^"]+">([^]*?)<\/script>/g)].map(m => m[1]).find(c => c.includes('acquireVsCodeApi'))!;
    assert.ok(shim.includes("globalThis.PDFUI.addTool(cleanup.id,'organize')"), 'recovery cleanup is available only in Organize');
    const sent: any[] = [];
    const g: any = { setTimeout, acquireVsCodeApi: () => ({ postMessage: (m: any) => sent.push(m) }), addEventListener() {}, document: { querySelectorAll: () => [] },
      PDFStudioNativeTransport: { create: (channel: any) => channel } };
    g.globalThis = g;
    vm.runInNewContext(shim, g);
    const channel = g.PDFStudioHost.createTransport({});
    assert.equal(JSON.stringify(await channel.request('list_recoveries', {})), '{"recoveries":[]}', 'the viewer sees no recoveries, so it shows no banner');
    assert.equal(sent.length, 0, 'and the worker is not asked');
    void channel.request('get_state', {});
    assert.equal(sent[0].op, 'get_state', 'other operations still reach the host');
    void g.dfvConfirm('Delete', 'Delete?');
    assert.equal(JSON.stringify([sent[1].op, sent[1].params]), '["ui.confirm",{"label":"Delete","message":"Delete?"}]');
  } finally { fx.close(); }
});

test('recovery cleanup confirms trusted host inventory; cancel and raw discard remove nothing', async () => {
  const empty = mkdtempSync(join(tmpdir(), 'dfv-cleanup-ui-'));
  const fx = await setup(empty);
  try {
    const records = [{ backup_id: 'bk_example', source_name: 'sample.pdf', created: 1, bytes: 512, fingerprint: 'manifest-digest' }];
    const calls: { op: string; params: any }[] = [];
    const doc = { host: { request: async (op: string, params: any) => {
      calls.push({ op, params });
      if (op === 'list_obsolete_recoveries') return { recoveries: records };
      assert.equal(op, 'discard_obsolete_recoveries');
      assert.deepEqual(params, { recoveries: records });
      return { count: 1, bytes: 512 };
    } } };
    const send = async (id: number, op = 'cleanup_recoveries', params: any = {}) => {
      await fx.provider.onMessage(doc, fx.webview, { type: 'req', id, op, params });
      return fx.posted.filter(m => m.id === id).pop();
    };
    fx.answer(() => undefined);
    assert.equal((await send(1)).value.cancelled, true);
    assert.deepEqual(calls.map(c => c.op), ['list_obsolete_recoveries']);
    assert.equal(fx.asked[0].opts.modal, true);
    assert.match(fx.asked[0].opts.detail, /sample\.pdf.*512 bytes/);
    assert.match(fx.asked[0].opts.detail, /cannot be recovered/);
    fx.answer(items => items[0]);
    assert.deepEqual((await send(2, 'cleanup_recoveries', { recoveries: [{ backup_id: 'forged' }] })).value, { count: 1, bytes: 512 });
    const before = calls.length;
    assert.equal((await send(3, 'discard_obsolete_recoveries', { recoveries: records })).error.code, 'REFUSED');
    assert.equal(calls.length, before, 'the webview cannot bypass confirmation');
  } finally { fx.close(); rmSync(empty, { recursive: true, force: true }); }
});

test('Export asks for the smaller copy once and falls back to the ordinary copy, without asking again, when it is signed or not smaller', { skip }, async () => {
  const empty = mkdtempSync(join(tmpdir(), 'dfv-export-compact-'));
  const fx = await setup(empty);
  const savedDialog = stub.window.showSaveDialog;
  try {
    const script = readFileSync(join(bundle, 'workspace.js'), 'utf8');
    assert.ok(script.includes("post('export_verified',{compact:true}"), 'Export requests the smaller copy');
    assert.ok(!script.includes('export-compact'), 'there is no separate Reduce file size button');
    let dialogs = 0;
    stub.window.showSaveDialog = async () => { dialogs++; return uri('/tmp/out.pdf'); };
    const run = async (id: number, answers: any[]) => {
      const calls: any[] = [];
      const doc = { uri: uri('/tmp/in.pdf'), host: { request: async (op: string, params: any) => {
        calls.push({ op, params }); const a = answers.shift(); if (a instanceof Error) throw a; return a; } } };
      await fx.provider.onMessage(doc, fx.webview, { type: 'req', id, op: 'export_verified', params: { compact: true } });
      return { calls, reply: fx.posted.filter(m => m.id === id).pop() };
    };
    const refusal = (reason: string) => Object.assign(new Error('refused'), { reason, refused: true });
    const copy = { path: '/tmp/out.pdf', length: 10, receipt: { state_id: 's' } };
    let r = await run(1, [{ ...copy, compact: true }]);
    assert.equal(r.calls.length, 1); assert.equal(r.calls[0].params.compact, true); assert.equal(r.reply.value.compact, true);
    for (const [id, reason] of [[2, 'compact_fidelity'], [3, 'compact_not_smaller']] as const) {
      dialogs = 0;
      r = await run(id, [refusal(reason), copy]);
      assert.deepEqual(r.calls.map(c => [c.op, c.params.compact, c.params.path]), [['export_verified', true, '/tmp/out.pdf'], ['export_verified', false, '/tmp/out.pdf']]);
      assert.equal(dialogs, 1, 'one save dialog, not one per attempt');
      assert.equal(r.reply.value, copy);
    }
    r = await run(4, [refusal('destination_protected')]);
    assert.equal(r.calls.length, 1, 'other refusals are not retried'); assert.equal(r.reply.error.message, 'refused');
  } finally { stub.window.showSaveDialog = savedDialog; fx.close(); rmSync(empty, { recursive: true, force: true }); }
});
