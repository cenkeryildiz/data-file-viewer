import vscodeStub from './stress/stubs/vscode';
import assert from 'node:assert/strict';
import test from 'node:test';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createPdfHost, formulaTools, RELEASED_STAGES, TOOL_STAGES, unreleasedTools } from '../src/pdfHost';

// The combined macOS candidate advertises the tools from all five PDF milestones.

const BIN = process.env.DFV_PDF_BIN;
const skip = !BIN || !existsSync(BIN) ? 'set DFV_PDF_BIN to the dfv-pdf binary' : false;
const uri = (p: string) => vscodeStub.Uri.file(p) as any;
const EXPOSED = ['annot.note', 'page.rotate', 'text.reflow', 'annot.draw', 'bookmark.add', 'link.set', 'page.watermark', 'privacy.redact'];

function tinyPdf(): Buffer {
  const objs = ['<< /Type /Catalog /Pages 2 0 R >>', '<< /Type /Pages /Kids [3 0 R] /Count 1 >>',
    '<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> >>'];
  let out = '%PDF-1.4\n';
  const at = objs.map((o, i) => { const n = out.length; out += `${i + 1} 0 obj\n${o}\nendobj\n`; return n; });
  const x = out.length;
  out += `xref\n0 4\n0000000000 65535 f \n${at.map(n => `${String(n).padStart(10, '0')} 00000 n \n`).join('')}trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n${x}\n%%EOF\n`;
  return Buffer.from(out, 'latin1');
}

test('R-GATE: the consolidated build exposes the five PDF milestones', () => {
  assert.deepEqual([...RELEASED_STAGES], [1, 2, 3, 4, 5]);
  const hidden = unreleasedTools().split(',');
  const known = Object.values(TOOL_STAGES).flatMap(group => group.tools.split(','));
  const layer = resolve(__dirname, '../../media/pdf-vscode');
  const text = readdirSync(layer).filter(f => f.endsWith('.js')).map(f => readFileSync(join(layer, f), 'utf8')).join('\n')
    + readFileSync(resolve(__dirname, '../../src/pdfEditorProvider.ts'), 'utf8');
  for (const id of hidden.filter(s => s.startsWith('#'))) assert.ok(text.includes(id.slice(1)), `${id} hides a control that exists`);
  // Every tool a layer file puts in the toolbar is either hidden or not a tool.
  for (const [, id] of text.matchAll(/\b(?:button|group|cleanup)\.id\s*=\s*'([^']+)'/g)) assert.ok(known.includes(`#${id}`) || formulaTools().split(',').includes(`#${id}`), `#${id} has no declared release group`);
});

test('R-GATE: unreleased operations are refused by the host, raw apply_edit included, and change nothing; formulas need the setting', { skip }, async () => {
  const dir = mkdtempSync(join(tmpdir(), 'dfv-pdf-gate-'));
  const ext = join(dir, 'ext');
  mkdirSync(join(ext, 'media', 'pdf', 'bin'), { recursive: true });
  symlinkSync(BIN!, join(ext, 'media', 'pdf', 'bin', 'dfv-pdf'));
  const source = join(dir, 'in.pdf');
  writeFileSync(source, tinyPdf());
  const host = await createPdfHost({ extensionPath: ext, extensionUri: uri(ext), globalStorageUri: uri(join(dir, 'store')), subscriptions: [] } as any, uri(source), () => false);
  try {
    const refused = async (op: string, params: object) => {
      const e: any = await host.request(op, params).then(() => null, x => x);
      assert.equal(e?.reason, 'tool_not_released', `${op} ${JSON.stringify(params)}: ${e?.message}`);
    };
    for (const group of Object.values(TOOL_STAGES).filter(g => !RELEASED_STAGES.has(g.stage))) for (const op of group.ops) {
      await refused(op, {});
      await refused('apply_edit', { command: { kind: op }, expected_revision: 0 });
    }
    await refused('apply_edit', { command: { kind: 'future.kind' }, expected_revision: 0 }); // a kind the viewer never named
    for (const op of [...TOOL_STAGES.formula.ops, ...TOOL_STAGES.formula_source.ops]) {
      const e: any = await host.request(op, {}).then(() => null, x => x);
      assert.equal(e?.reason, 'formula_editing_disabled', `${op}: ${e?.message}`);
    }
    const caps: any = await host.request('get_capabilities', {});
    for (const kind of EXPOSED) assert.ok(caps.edit_kinds.includes(kind), `${kind} is unavailable`);
    for (const list of ['methods', 'operations']) for (const m of caps[list] ?? [])
      assert.ok(![...TOOL_STAGES.formula.ops, ...TOOL_STAGES.formula_source.ops].includes(m), `${m} is advertised with formula editing off`);
    assert.ok(!caps.edit_kinds.some((kind: string) => kind.startsWith('formula.')), 'formula kinds are offered while the setting is off');
    for (const kind of ['annot.note', 'page.rotate', 'text.replace']) assert.ok(caps.edit_kinds.includes(kind), `${kind} stays available`);
    const state: any = await host.request('get_state', {});
    assert.equal(state.revision, 0); assert.equal(state.dirty, false);
    assert.deepEqual(readFileSync(source), tinyPdf());
  } finally { host.dispose(); rmSync(dir, { recursive: true, force: true }); }
});
