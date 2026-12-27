import test from 'node:test';
import assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as path from 'node:path';
import * as os from 'node:os';
import { performance } from 'node:perf_hooks';
import { createPdfHost, formulaTools, RELEASED_STAGES, TOOL_STAGES, unreleasedTools } from '../src/pdfHost';
import { NativeTableClient } from '../src/backend/native';
import { nativeWorkerUsage } from '../src/native/supervisor';

const root = path.resolve(__dirname, '../..');
const settle = (p: Promise<unknown>) => p.then(value => ({ value }), (error: any) => ({ error }));
async function until(condition: () => boolean, label: string) {
  for (const end = performance.now() + 4000; performance.now() < end;) {
    if (condition()) return;
    await new Promise<void>(resolve => setImmediate(resolve));
  }
  assert.fail(label);
}
async function fixture(formulaEditing = false) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'dfv-pdf-bounds-'));
  const executable = path.join(dir, 'media/pdf/bin/dfv-pdf'), source = path.join(dir, 'original.pdf'), log = path.join(dir, 'calls');
  fs.mkdirSync(path.dirname(executable), { recursive: true }); fs.writeFileSync(source, 'private fixture source');
  fs.writeFileSync(executable, `#!${process.execPath}\nprocess.env.DFV_FAKE_PDF_LOG=${JSON.stringify(log)};\n${fs.readFileSync(path.join(root, 'test/fakePdfWorker.cjs'), 'utf8')}`, { mode: 0o700 });
  const host = await createPdfHost({ extensionPath: dir, globalStorageUri: { fsPath: path.join(dir, 'state') } } as any, { fsPath: source } as any, () => formulaEditing);
  const calls = () => fs.readFileSync(log, 'utf8').trim().split('\n').map(line => JSON.parse(line));
  return { host, calls, close: async () => {
    host.dispose(); await until(() => nativeWorkerUsage().workers.every(w => w.feature !== 'pdf'), 'PDF child did not exit');
    assert.equal(fs.readFileSync(source, 'utf8'), 'private fixture source'); fs.rmSync(dir, { recursive: true, force: true });
  } };
}

test('PDF host bounds pending reads and preserves control capacity when its request queue is full', async () => {
  const f = await fixture();
  const held: Promise<any>[] = [];
  try {
    for (let i = 0; i < 61; i++) held.push(settle(f.host.request('get_state', { fault: 'hang' })));
    const overflow: any = await settle(f.host.request('get_state', { fault: 'hang' }));
    assert.equal(overflow.error.code, 'RESOURCE_LIMIT');
    assert.deepEqual(await f.host.request('cancel_search', { search_id: 'test-job' }), { cancelled: true });
    await until(() => f.calls().filter(c => c.method === 'get_state').length === 61, 'expected exactly 61 wire reads');
    f.host.dispose();
    const outcomes = await Promise.all(held); assert.ok(outcomes.every(o => o.error.code === 'WORKER_EXITED'));
  } finally { await f.close(); }
});

test('a read the worker turns away because four are pending is sent again', async () => {
  const f = await fixture();
  try {
    assert.equal((await f.host.request('get_state', { fault: 'reads-full' }) as any).session_id, 'test-session');
    assert.equal(f.calls().filter(c => c.params?.fault === 'reads-full').length, 4);
  } finally { await f.close(); }
});

test('PDF frame and pending serialized-byte limits refuse before send, including multibyte payloads', async () => {
  const f = await fixture(); const held: Promise<any>[] = [];
  try {
    const tooLarge: any = await settle(f.host.request('get_state', { pad: 'é'.repeat(4 * 1024 * 1024) }));
    assert.equal(tooLarge.error.code, 'RESOURCE_LIMIT');
    const pad = 'x'.repeat(8 * 1024 * 1024 - 1024);
    for (let i = 0; i < 3; i++) held.push(settle(f.host.request('get_state', { fault: 'hang', pad })));
    const overflow: any = await settle(f.host.request('get_state', { fault: 'hang', pad }));
    assert.equal(overflow.error.code, 'RESOURCE_LIMIT');
    assert.deepEqual(await f.host.request('cancel_search', { search_id: 'test-job' }), { cancelled: true });
    assert.equal(f.calls().filter(c => c.method === 'get_state').length, 3);
    f.host.dispose(); await Promise.all(held);
  } finally { await f.close(); }
});

test('PDF outer mutation queue is bounded before dispatch and close settles every accepted operation without replay', async () => {
  const f = await fixture(); const held: Promise<any>[] = [];
  try {
    for (let i = 0; i < 61; i++) held.push(settle(f.host.request('page.rotate', { pages: [0], degrees: 90, fault: 'hang' })));
    const overflow: any = await settle(f.host.request('page.rotate', { pages: [0], degrees: 90 }));
    assert.equal(overflow.error.code, 'RESOURCE_LIMIT');
    await until(() => f.calls().some(c => c.method === 'apply_edit'), 'first mutation was not sent');
    f.host.dispose(); const outcomes = await Promise.all(held);
    assert.ok(outcomes.every(o => o.error));
    assert.equal(f.calls().filter(c => c.method === 'apply_edit').length, 1);
  } finally { await f.close(); }
});

test('oversized partial/complete and malformed PDF frames stop only the offending child; invalid resource chunks cannot loop', async () => {
  const table = await NativeTableClient.start({ executable: process.execPath, args: [path.join(root, 'test/fakeNativeWorker.cjs'), 'echo'] });
  try {
    for (const fault of ['oversized-partial', 'oversized-line', 'malformed-frame', 'resource', 'resource-base64']) {
      const f = await fixture();
      try {
        const outcome: any = await settle(f.host.request('get_state', { fault }));
        assert.equal(outcome.error.code, fault.startsWith('resource') ? 'protocol_error' : 'WORKER_EXITED');
        if (fault.startsWith('resource')) assert.equal(f.calls().filter(c => c.method === 'read_resource').length, 1);
        assert.ok(await table.call('ping'), 'unrelated feature remains usable');
      } finally { await f.close(); }
    }
  } finally { await table.close(); }
});

test('hung PDF reads stop after native deadline plus host grace; a pending mutation has no invented execution timeout', async t => {
  const f = await fixture();
  try {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const hung = settle(f.host.request('get_state', { fault: 'hang' }));
    t.mock.timers.tick(34999); let done = false; void hung.then(() => { done = true; }); await Promise.resolve(); assert.equal(done, false);
    t.mock.timers.tick(1); const result: any = await hung;
    assert.equal(result.error.code, 'WORKER_EXITED'); assert.match(result.error.message, /30-second deadline.*5-second/);
    t.mock.timers.reset();
  } finally { t.mock.timers.reset(); await f.close(); }
  const m = await fixture();
  try {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    let mutationDone = false, readDone = false;
    const mutation = settle(m.host.request('page.rotate', { pages: [0], degrees: 90, fault: 'hold-mutation' })).then(o => { mutationDone = true; return o; });
    await until(() => m.calls().some(c => c.method === 'apply_edit'), 'pending mutation was not sent');
    const read = settle(m.host.request('get_state', { fault: 'hang' })).then(o => { readDone = true; return o; });
    t.mock.timers.tick(70000); await Promise.resolve(); assert.equal(mutationDone, false); assert.equal(readDone, false);
    await m.host.request('cancel_search', { search_id: 'test-job', resume: true });
    const completed: any = await mutation; assert.equal(completed.error, undefined);
    t.mock.timers.tick(34999); await Promise.resolve(); assert.equal(readDone, false);
    t.mock.timers.tick(1); const timedOut: any = await read; assert.equal(timedOut.error.code, 'WORKER_EXITED');
    t.mock.timers.reset();
    assert.equal(m.calls().filter(c => c.method === 'apply_edit').length, 1);
  } finally { t.mock.timers.reset(); await m.close(); }
});

test('R-GATE: tools of unreleased PDF stages are absent from capabilities and refused before the worker, raw apply_edit included; formulas follow the setting', async () => {
  const f = await fixture();
  try {
    const gated = Object.values(TOOL_STAGES).filter(g => !RELEASED_STAGES.has(g.stage)).flatMap(g => g.ops);
    const caps: any = await f.host.request('get_capabilities', {});
    for (const kind of ['annot.note', 'text.reflow', 'annot.draw', 'privacy.redact']) {
      assert.ok(caps.edit_kinds.includes(kind), kind);
    }
    assert.ok(!caps.edit_kinds.some((kind: string) => kind.startsWith('formula.')));
    for (const kind of ['bookmark.add', 'link.set', 'page.watermark', 'page.header_footer']) {
      assert.ok(!caps.edit_kinds.includes(kind), `${kind} was removed`);
      assert.equal(((await settle(f.host.request('apply_edit', { command: { kind } }))) as any).error?.reason, 'tool_not_released', kind);
    }
    assert.deepEqual(caps.methods, ['get_state', 'list_recoveries']);
    for (const op of gated) {
      const direct: any = await settle(f.host.request(op, { page: 0 }));
      assert.equal(direct.error?.reason, 'tool_not_released', op);
      assert.equal(direct.error.status, 422);
      const raw: any = await settle(f.host.request('apply_edit', { command: { kind: op } }));
      assert.equal(raw.error?.reason, 'tool_not_released', `apply_edit ${op}`);
    }
    const unknown: any = await settle(f.host.request('apply_edit', { command: { kind: 'future.kind' } }));
    assert.equal(unknown.error?.reason, 'tool_not_released', 'a kind the viewer never named is refused');
    const formulas = [...TOOL_STAGES.formula.ops, ...TOOL_STAGES.formula_source.ops];
    for (const op of formulas) {
      assert.equal(((await settle(f.host.request(op, { page: 0 }))) as any).error?.reason, 'formula_editing_disabled', op);
      if (op.startsWith('formula.')) assert.equal(((await settle(f.host.request('apply_edit', { command: { kind: op } }))) as any).error?.reason, 'formula_editing_disabled', `apply_edit ${op}`);
    }
    assert.equal(((await f.host.request('get_math_capabilities', {})) as any).available, false);
    assert.ok(!f.calls().some(c => [...gated, ...formulas].includes(c.method) || [...gated, 'future.kind', ...formulas].includes(c.params?.command?.kind)), 'no gated request reached the worker');
    await f.host.request('page.rotate', { pages: [0], degrees: 90 }); // 0.1.x edits still pass
    const sent = f.calls(); assert.equal(sent[sent.length - 2].params.command.kind, 'page.rotate');
    for (const id of ['#shapes-tools', '#word-count-tool', '#redact-tool', '#clear-details', '#cleanup-recoveries'])
      assert.ok(!unreleasedTools().split(',').includes(id), `${id} is available in its workspace`);
    assert.ok(!unreleasedTools().includes('#formula-insert') && formulaTools().includes('#formula-insert'), 'formula tools are released but hidden with the setting');
  } finally { await f.close(); }
  const on = await fixture(true);
  try {
    const caps: any = await on.host.request('get_capabilities', {});
    for (const kind of ['formula.insert', 'formula.replace', 'formula.replace_pdftex', 'annot.draw', 'privacy.redact']) {
      assert.ok(caps.edit_kinds.includes(kind), kind);
    }
    assert.deepEqual(caps.methods, ['get_state', 'list_formulas', 'list_recoveries']);
    assert.equal(((await on.host.request('get_math_capabilities', {})) as any).available, false, 'the bundle\'s own LaTeX mode stays off');
    await on.host.request('formula.insert', { page: 0, x: 1, y: 1, source: 'x' });
    assert.equal(on.calls().filter(c => c.params?.command?.kind === 'formula.insert').length, 1, 'with the setting on a formula edit reaches the worker');
  } finally { await on.close(); }
});
