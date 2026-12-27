// Extension-side host for the Rust PDF worker (dfv-pdf, stdio protocol). No PDF processing here.
// Ported from the bundle's ui/nativeHost.mjs + ui/launch.mjs + tests/worker_host/host.mjs, minus HTTP/Chrome.
import type * as vscode from 'vscode';
import type { ChildProcess } from 'node:child_process';
import { EventEmitter } from 'node:events';
import * as crypto from 'node:crypto';
import * as fs from 'node:fs';
import * as path from 'node:path';
import { SourceDrafts } from './sourceDrafts';
import { spawnWorker, WorkerCapacityError } from './native/supervisor';

export interface PdfHost {
  request(method: string, params: unknown): Promise<unknown>;
  exportTo(target: vscode.Uri): Promise<void>;
  dispose(): void;
}

// The engine's typed refusals of the smaller-copy rewrite: a signed PDF, or a rewrite that is not smaller.
export const NO_SMALLER_COPY = new Set(['compact_fidelity', 'compact_not_smaller']);
const PROTOCOL_VERSION = 1;
const MAX_FRAME_BYTES = 8 * 1024 * 1024;
const MAX_RESOURCE_BYTES = 32 * 1024 * 1024;
const MAX_PENDING_REQUESTS = 65; // Native scheduler: 64 queued plus one active request.
const CONTROL_SLOTS = 4;
const READ_WATCHDOG_MS = 30000 + 5000;
const EDITS = new Set(['annot.note', 'annot.mark', 'annot.update', 'annot.delete', 'annot.draw', 'annot.move', 'annot.resize', 'annot.style', 'annot.reply', 'annot.review',
  'privacy.metadata', 'privacy.remove_hidden', 'privacy.redact',
  'page.rotate', 'page.delete', 'page.reorder', 'text.insert', 'object.edit', 'form.fill', 'form.reset', 'form.create', 'form.update', 'form.bulk', 'form.duplicate', 'form.delete', 'form.tab_order', 'form.flatten', 'layer.set', 'tag.update', 'tag.move', 'tag.make', 'tag.artifact', 'text.replace', 'text.style', 'text.reflow', 'list.remove_marker', 'formula.insert', 'formula.replace', 'formula.replace_pdftex']);
const MUTATIONS = new Set(['apply_edit', 'commit_edit', 'undo', 'redo', 'revert_to_saved', 'export_verified', 'create_backup']);
const READS = new Set(['get_capabilities', 'get_state', 'list_form_fields', 'list_layers', 'get_structure', 'get_document_info', 'get_navigation', 'get_page_links', 'get_page_text', 'get_page_lines', 'search_page', 'list_annotations', 'get_font', 'render_page', 'start_search', 'read_search', 'cancel_search', 'start_outline_analysis', 'read_outline_analysis', 'cancel_outline_analysis', 'cancel_edit', 'prepare_edit', 'probe_text', 'get_block', 'list_formulas', 'mark_saved', 'list_recoveries', ...MUTATIONS]);
const CONTROLS = new Set(['cancel_request', 'cancel_search', 'cancel_outline_analysis', 'cancel_edit', 'release_resource', 'close_document', 'shutdown']);
const UNTIMED = new Set([...MUTATIONS, 'mark_saved', 'open_document', 'restore_backup', 'close_document', 'delete_backup', 'shutdown']);
// R-GATE: each PDF tool group is tied to its acceptance milestone.
// a stage release adds its number to RELEASED_STAGES and changes nothing else. Unreleased groups are refused here (also as raw
// apply_edit) and dropped from get_capabilities; `tools` are the toolbar selectors pdfEditorProvider hides. Refill, notes/marks,
// page operations, search, export and recovery shipped in 0.1.x and are not gated.
// The consolidated 0.3.0 candidate includes all five PDF milestones.
export const RELEASED_STAGES = new Set<number>([1, 2, 3, 4, 5]);
export const TOOL_STAGES: Record<string, { stage: number; ops: string[]; tools: string }> = {
  formula: { stage: 1, ops: ['formula.insert', 'formula.replace', 'list_formulas'], tools: '#formula-insert,#formula-edit,#formula-toggle' },
  formula_source: { stage: 1, ops: ['formula.replace_pdftex'], tools: '' },
  drawing: { stage: 3, ops: ['annot.draw', 'annot.move', 'annot.resize', 'annot.style', 'annot.reply', 'annot.review'], tools: '#shapes-tools' },
  word_count: { stage: 4, ops: [], tools: '#word-count-tool' }, // counts in the webview from get_page_lines (0.1.x); hidden only
  anonymise_redact: { stage: 5, ops: ['privacy.metadata', 'privacy.remove_hidden', 'privacy.redact'], tools: '#redact-tool,#clear-details' },
  recovery_cleanup: { stage: 5, ops: ['list_obsolete_recoveries', 'discard_obsolete_recoveries'], tools: '#cleanup-recoveries' },
};
// apply_edit and get_capabilities.edit_kinds pass only these base kinds and the ops of released groups, so a kind the viewer
// never named (a removed tool's, a later stage's, or one the engine adds) is refused rather than let through.
const BASE_KINDS = ['annot.note', 'annot.mark', 'annot.update', 'annot.delete', 'page.rotate', 'page.delete', 'page.reorder', 'text.insert', 'object.edit', 'form.fill', 'form.reset', 'form.create', 'form.update', 'form.bulk', 'form.duplicate', 'form.delete', 'form.tab_order', 'form.flatten', 'layer.set', 'tag.update', 'tag.move', 'tag.make', 'tag.artifact', 'text.replace', 'text.style', 'text.reflow', 'list.remove_marker'];
// In the worker's method table but answered `not_implemented`, so never advertised.
const UNIMPLEMENTED = new Set(['analyze_formula', 'prepare_formula', 'probe_style', 'math_capabilities']);
const releasedKind = (kind: string) => BASE_KINDS.includes(kind) || Object.values(TOOL_STAGES).some(g => RELEASED_STAGES.has(g.stage) && g.ops.includes(kind));
const isFormula = (op: unknown) => typeof op === 'string' && (op.startsWith('formula.') || TOOL_STAGES.formula.ops.includes(op));
const unreleasedGroups = () => Object.values(TOOL_STAGES).filter(g => !RELEASED_STAGES.has(g.stage));
const unreleased = (op: unknown) => typeof op === 'string' && unreleasedGroups().some(g => g.ops.includes(op));
/** Toolbar selectors of every unreleased group, for the webview's hiding style. */
export const unreleasedTools = () => [...new Set(unreleasedGroups().map(g => g.tools).filter(Boolean))].join(',');
/** Toolbar selectors of the formula tools, hidden while dataFileViewer.formulaEditing is off. */
export const formulaTools = () => TOOL_STAGES.formula.tools;
const STATUSES: Record<string, number> = { SESSION_CLOSED: 409, STALE_REVISION: 409, STALE_GEOMETRY: 409, CANCELLED: 409, REFUSED: 422, INTEGRITY_FAILED: 422, HISTORY_LIMIT: 422, RECOVERY_FAILED: 500, PROTOCOL_ERROR: 400, NOT_FOUND: 404, INVALID_ARGUMENT: 400, UNAVAILABLE: 503, VERSION_GONE: 410, RESOURCE_LIMIT: 413, TIMEOUT: 504 };

type Err = Error & { code?: string; reason?: string; status?: number; details?: any; engineCode?: string };
const hostError = (code: string, message: string, extra: object = {}): Err => Object.assign(new Error(message), { code, reason: code.toLowerCase(), ...extra });
// An error the worker or host answered with is a refusal the viewer can show verbatim (it reads body.detail);
// only WORKER_EXITED means no answer arrived, which the viewer rightly reports as a lost connection.
const asRefusal = (e: any): Err => {
  if (!(e instanceof Error)) e = hostError('INTERNAL_ERROR', String(e), { status: 500 });
  if (e.refused !== undefined || e.code === 'WORKER_EXITED') return e;
  e.status ??= STATUSES[e.engineCode ?? e.code] ?? 500;
  return Object.assign(e, { refused: true, body: { detail: e.message, code: e.code, reason: e.reason, details: e.details } });
};
const sha256 = (b: Buffer) => crypto.createHash('sha256').update(b).digest('hex');

/** Newline-delimited JSON frames on the child's stdio; one live child per instance. */
class Worker extends EventEmitter {
  private nextId = 1;
  private pending = new Map<number, { resolve(v: any): void; reject(e: Err): void; method: string; release(): void; timer?: NodeJS.Timeout }>();
  private reserved = 0;
  private pendingBytes = 0;
  private chunks: Buffer[] = [];
  private buffered = 0;
  private readonly exited: Promise<void>;
  stderr = '';
  alive = true;
  constructor(private child: ChildProcess) {
    super();
    this.exited = new Promise(resolve => {
      child.once('exit', () => resolve());
      child.once('error', () => { if (child.pid === undefined) resolve(); });
    });
    child.stdout!.on('data', c => this.onData(c));
    child.stderr!.on('data', c => { this.stderr = (this.stderr + c.toString('utf8')).slice(-4000); });
    child.on('exit', (code, signal) => this.gone(`exit ${code ?? signal}`));
    child.on('error', e => this.gone(e.message));
    child.stdin!.on('error', () => { /* surfaced through the exit path */ });
  }
  private gone(why: string) {
    if (!this.alive) return;
    this.alive = false;
    for (const { reject, method, release, timer } of this.pending.values()) {
      if (timer) clearTimeout(timer);
      release();
      // Not proof that a mutation did not happen; never resubmitted automatically.
      reject(hostError('WORKER_EXITED', `The PDF worker stopped during ${method} (${why}). The operation may or may not have been applied.`));
    }
    this.pending.clear();
    this.chunks = []; this.buffered = 0;
    this.emit('exit', why);
  }
  private fail(why: string) { this.gone(why); this.child.kill('SIGKILL'); }
  private reserve(bytes: number, control = false): () => void {
    if (!this.alive) throw hostError('WORKER_EXITED', 'The PDF worker is not running.');
    if (bytes - 1 > MAX_FRAME_BYTES || this.reserved >= MAX_PENDING_REQUESTS - (control ? 0 : CONTROL_SLOTS)
      || this.pendingBytes + bytes > MAX_RESOURCE_BYTES - (control ? 0 : MAX_FRAME_BYTES))
      throw hostError('RESOURCE_LIMIT', 'The PDF request exceeds the frame or pending-request budget. Wait for pending work to finish.', { status: 413 });
    this.reserved++; this.pendingBytes += bytes;
    let held = true;
    return () => { if (held) { held = false; this.reserved--; this.pendingBytes -= bytes; } };
  }
  reserveQueued(op: string, params: unknown) {
    return this.reserve(Buffer.byteLength(JSON.stringify({ op, params }), 'utf8') + 1);
  }
  private refreshReadTimers() {
    // A read queued behind a mutation cannot establish a safe mutation execution deadline.
    const mutationPending = [...this.pending.values()].some(p => UNTIMED.has(p.method));
    for (const p of this.pending.values()) {
      if (mutationPending || UNTIMED.has(p.method)) { if (p.timer) clearTimeout(p.timer); p.timer = undefined; }
      else if (!p.timer) p.timer = setTimeout(() => this.fail(`read/control ${p.method} exceeded its 30-second deadline plus 5-second host grace`), READ_WATCHDOG_MS);
    }
  }
  private onData(chunk: Buffer) {
    if (!this.alive) return;
    let rest = chunk;
    while (rest.length) {
      const nl = rest.indexOf(0x0a), piece = nl < 0 ? rest : rest.subarray(0, nl);
      if (this.buffered + piece.length > MAX_FRAME_BYTES) { this.fail('a PDF response exceeded the 8 MiB frame limit'); return; }
      this.chunks.push(piece); this.buffered += piece.length;
      if (nl < 0) break;
      const line = Buffer.concat(this.chunks, this.buffered);
      this.chunks = []; this.buffered = 0;
      rest = rest.subarray(nl + 1);
      let frame: any;
      try { frame = JSON.parse(line.toString('utf8')); } catch { this.fail('the PDF worker sent malformed JSON'); return; }
      if (!frame || typeof frame !== 'object' || Array.isArray(frame) || frame.protocol_version !== PROTOCOL_VERSION) { this.fail('the PDF worker sent an invalid protocol frame'); return; }
      if ('event' in frame) { this.emit('event', frame); continue; }
      const waiter = this.pending.get(frame.request_id);
      if (!waiter || frame.error?.details?.duplicate) continue;
      this.pending.delete(frame.request_id);
      if (waiter.timer) clearTimeout(waiter.timer);
      waiter.release();
      this.refreshReadTimers();
      if (frame.error) {
        const e = frame.error;
        waiter.reject(Object.assign(new Error(e.message), { code: e.code, reason: e.reason, details: e.details || {}, engineCode: e.code }));
      } else waiter.resolve(frame.result);
    }
  }
  /** The worker takes four reads at a time for a file and turns away the next before starting it; that one is sent again. */
  async request(method: string, o: { sessionId?: string; expectedRevision?: number; params?: unknown } = {}): Promise<any> {
    const until = Date.now() + 10_000;
    for (let pause = 10; ; pause = Math.min(pause * 2, 200)) {
      try { return await this.send(method, o); }
      catch (e) {
        if ((e as Err).reason !== 'session_reads_full' || Date.now() > until) throw e;
        await new Promise(resolve => setTimeout(resolve, pause));
      }
    }
  }
  private send(method: string, o: { sessionId?: string; expectedRevision?: number; params?: unknown }): Promise<any> {
    if (!this.alive) return Promise.reject(hostError('WORKER_EXITED', 'The PDF worker is not running.'));
    const id = this.nextId++;
    const frame: any = { protocol_version: PROTOCOL_VERSION, request_id: id, method };
    if (o.sessionId !== undefined) frame.session_id = o.sessionId;
    if (o.expectedRevision !== undefined) frame.expected_revision = o.expectedRevision;
    if (o.params !== undefined) frame.params = o.params;
    const json = JSON.stringify(frame);
    let release: () => void;
    try { release = this.reserve(Buffer.byteLength(json, 'utf8') + 1, CONTROLS.has(method)); }
    catch (error) { return Promise.reject(error); }
    const data = Buffer.from(json + '\n', 'utf8');
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method, release });
      this.refreshReadTimers();
      try { this.child.stdin!.write(data); } catch { this.fail(`the request pipe failed during ${method}`); }
    });
  }
  async readResource(sessionId: string, resource: any): Promise<Buffer> {
    const parts: Buffer[] = [];
    let offset = 0;
    for (;;) {
      const r = await this.request('read_resource', { sessionId, params: { handle: resource.handle, offset } });
      if (!r || r.handle !== resource.handle || r.offset !== offset || r.total !== resource.length || r.mime !== resource.mime
        || !Number.isSafeInteger(r.length) || r.length < 0 || r.length > resource.length - offset || typeof r.eof !== 'boolean'
        || r.eof !== (offset + r.length === resource.length) || (!r.eof && r.length === 0)
        || typeof r.data !== 'string' || r.data.length !== Math.ceil(r.length / 3) * 4)
        throw hostError('PROTOCOL_ERROR', 'The PDF worker returned an invalid or non-progressing resource chunk.');
      const piece = Buffer.from(r.data, 'base64');
      if (piece.length !== r.length || piece.toString('base64') !== r.data) throw hostError('PROTOCOL_ERROR', 'The PDF resource chunk has invalid base64 bytes.');
      parts.push(piece);
      offset += r.length;
      if (r.eof) break;
    }
    const out = Buffer.concat(parts);
    if (out.length !== resource.length) throw hostError('PROTOCOL_ERROR', `Resource read ${out.length} of ${resource.length} bytes.`);
    return out;
  }
  stop(): Promise<void> {
    if (!this.alive) return this.exited;
    return new Promise(resolve => {
      const timer = setTimeout(() => this.child.kill('SIGKILL'), 5000);
      this.once('exit', () => { clearTimeout(timer); resolve(); });
      this.child.stdin!.end();
    });
  }
}

export async function createPdfHost(context: vscode.ExtensionContext, sourceUri: vscode.Uri, formulaEnabled: () => boolean = () => false): Promise<PdfHost> {
  if (process.platform !== 'darwin' || process.arch !== 'arm64') throw new Error('The PDF editor currently supports macOS on Apple silicon (arm64) only.');
  const executable = path.join(context.extensionPath, 'media', 'pdf', 'bin', 'dfv-pdf');
  const source = sourceUri.fsPath;
  // Everything the host writes lives here, never beside the original.
  const store = context.globalStorageUri.fsPath;
  const dirs = { recovery: path.join(store, 'pdf-recovery'), work: path.join(store, 'pdf-work'), drafts: path.join(store, 'pdf-drafts') };
  for (const d of Object.values(dirs)) fs.mkdirSync(d, { recursive: true, mode: 0o700 });
  if (!fs.existsSync(executable) && !fs.existsSync(`${executable}.br`)) throw hostError('UNAVAILABLE', `The PDF engine is missing from this extension build (${executable}).`, { status: 503 });
  try { fs.accessSync(source, fs.constants.R_OK); } catch { throw hostError('NOT_FOUND', `Cannot read ${source}.`, { status: 404 }); }

  let worker!: Worker;
  let state: any;
  let disposed = false;
  let needsRestart = false;
  let ownMutations = 0;

  const launch = async () => {
    let child: ChildProcess;
    try {
      child = spawnWorker('pdf', executable, ['--stdio'], {
        cwd: dirs.work,
        env: { ...process.env, PATH: '/nonexistent-no-python', TMPDIR: dirs.work, DFV_PDF_RECOVERY_ROOT: dirs.recovery },
        stdio: ['pipe', 'pipe', 'pipe'],
      });
    } catch (error) {
      if (error instanceof WorkerCapacityError) throw hostError('RESOURCE_LIMIT', error.message, { status: 413 });
      throw error;
    }
    const w = new Worker(child);
    w.on('exit', () => { if (!disposed && worker === w) needsRestart = true; });
    w.on('event', (e: any) => { if (e.session_id === state?.session_id && e.state && !ownMutations) state = e.state; });
    worker = w;
    try { state = await w.request('open_document', { params: { source_path: source } }); }
    catch (e) { void w.stop(); throw failure(e as Err); }
  };
  await launch();

  function failure(error: Err): Err {
    if (!error.code || error.code === 'WORKER_EXITED' || error.status) return error;
    const reason = error.reason || 'internal_error';
    return Object.assign(new Error(error.message), { code: reason, reason, engineCode: error.code, status: STATUSES[error.code] ?? 500, details: error.details });
  }

  // Restart is lazy and explicit: the caller is told once that in-memory edits are gone.
  let restarting: Promise<void> | undefined;
  const recover = () => restarting ??= (async () => {
    try { await worker.stop(); await launch(); needsRestart = false; } finally { restarting = undefined; }
  })();

  let writes: Promise<unknown> = Promise.resolve();
  function request(op: string, params: unknown = {}): Promise<unknown> {
    if (disposed) return Promise.reject(hostError('SESSION_CLOSED', 'The PDF host is closed.', { status: 409 }));
    const p = (params ?? {}) as Record<string, any>;
    const gated = op === 'apply_edit' ? p.command?.kind : op;
    if (unreleased(gated) || (op === 'apply_edit' && typeof gated === 'string' && !releasedKind(gated)))
      return Promise.reject(hostError('REFUSED', `${gated} is not available in this release of Data File Viewer.`, { reason: 'tool_not_released', status: 422 }));
    if (!EDITS.has(op) && !MUTATIONS.has(op) && op !== 'restore_recovery' && op !== 'mark_saved') return dispatch(op, p);
    if (needsRestart) return dispatch(op, p);
    let release: () => void;
    try { release = worker.reserveQueued(op, p); }
    catch (error) { return Promise.reject(failure(error as Err)); }
    const sessionId = state.session_id;
    const result = writes.then(() => {
      release();
      if (state.session_id !== sessionId) throw failure(hostError('STALE_REVISION', 'The document session changed before this request was sent.', { reason: 'stale_session' }));
      return dispatch(op, p);
    }).finally(release);
    writes = result.catch(() => { });
    return result;
  }

  async function dispatch(op: string, params: Record<string, any>): Promise<any> {
    if (needsRestart) {
      try { await recover(); } catch (e) { throw hostError('WORKER_UNAVAILABLE', `The PDF worker could not be restarted: ${(e as Error).message}`, { status: 503 }); }
      throw hostError('WORKER_RESTARTED', 'The PDF worker stopped and was restarted. The document was reopened from the original file; edits not exported or backed up are lost. Check recovered sessions before continuing.', { status: 503 });
    }
    if (op === 'list_obsolete_recoveries' || op === 'discard_obsolete_recoveries') {
      const listed = await worker.request('list_recoveries', { params: { sweep: false } });
      const records = listed.recoveries.filter((r: any) => Number.isSafeInteger(r.bytes) && r.bytes >= 0);
      if (op === 'list_obsolete_recoveries') return { recoveries: records.map((r: any) => ({ backup_id: r.backup_id, source_name: r.source_name, created: r.created, bytes: r.bytes, fingerprint: r.fingerprint })) };
      const approved = params.recoveries;
      if (!Array.isArray(approved) || !approved.length || approved.length > 256
        || new Set(approved.map(r => r?.backup_id)).size !== approved.length
        || approved.some(r => !records.some((v: any) => v.backup_id === r?.backup_id && v.created === r.created && v.bytes === r.bytes && v.fingerprint === r.fingerprint)))
        throw failure(hostError('STALE_REVISION', 'The recoverable sessions changed. Review the cleanup again.', { reason: 'recovery_changed' }));
      let count = 0, bytes = 0;
      try {
        for (const r of approved) {
          const removed = await worker.request('delete_backup', { params: { backup_id: r.backup_id, cleanup: { created: r.created, bytes: r.bytes, fingerprint: r.fingerprint } } });
          if (removed.deleted) { count++; bytes += r.bytes; }
        }
      } catch {
        throw failure(hostError('REFUSED', `Removed ${count} recovery session(s), freeing ${bytes} bytes. Cleanup stopped because a remaining record could not be safely removed.`, { reason: 'recovery_cleanup_incomplete' }));
      }
      return { count, bytes };
    }
    if (['list_drafts', 'checkpoint_draft', 'discard_draft'].includes(op)) {
      const info = await request('get_document_info') as any;
      if (op !== 'list_drafts' && params.doc !== info.doc) throw failure(hostError('STALE_REVISION', 'This draft belongs to another document session.', { reason: 'stale_draft' }));
      try {
        const store = new SourceDrafts(dirs.drafts, info.path);
        if (op === 'list_drafts') return store.list(info.source_digest);
        if (op === 'discard_draft') return store.discard(params.id, params.generation);
        return store.put(params.draft, { source_digest: info.source_digest, verified_digest: info.verified_digest, verified_length: info.verified_length, revision: info.revision, doc: info.doc, matches_draft_revision: params.draft?.base_revision === info.revision });
      } catch { throw failure(hostError('UNAVAILABLE', 'Draft recovery could not be confirmed. Keep the editor open and copy your source before closing.', { reason: 'draft_recovery_unavailable' })); }
    }
    if (op === 'restore_recovery') {
      const current = await request('get_state') as any;
      if (current.revision !== params.revision || current.dirty) throw failure(hostError('STALE_REVISION', 'Export current changes before restoring another session.', { reason: 'stale_state' }));
      const records = await request('list_recoveries') as any;
      const record = records.recoveries.find((r: any) => r.backup_id === params.backup_id);
      if (!record) throw failure(hostError('NOT_FOUND', 'This recovery is no longer available.', { reason: 'not_found' }));
      const previous = state.session_id;
      ownMutations++;
      let restored: any;
      try {
        restored = await worker.request('restore_backup', { params: { backup_path: record.path } });
        // Keep the previous session until its replacement has reopened.
        await worker.request('close_document', { sessionId: previous });
        state = restored.state;
        // The restored session has written its own record; the old one would be offered again as a second session.
        // Only dropped once the new record is confirmed, so a failed checkpoint never leaves the edits with no record at all.
        if (restored.state.recovery === 'ok') await worker.request('delete_backup', { params: { backup_id: params.backup_id } }).catch(() => { });
        return restored;
      } catch (e) {
        if (restored) {
          try { await worker.request('close_document', { sessionId: restored.state.session_id, params: { disposition: 'discard' } }); }
          catch (c) { throw failure(hostError('RECOVERY_FAILED', 'Recovery was not switched and its extra session could not be closed.', { reason: 'recovery_cleanup_failed', details: { previous_session_id: previous, restored_session_id: restored.state.session_id, close_error: (e as Error).message, cleanup_error: (c as Error).message } })); }
        }
        throw failure(e as Err);
      } finally { ownMutations--; }
    }
    let method = op, args: Record<string, any> = { ...params };
    // The viewer bundle's own LaTeX-in-text-box mode and "draw a box" formula toggle stay off; formulas go through the Insert/Edit Formula tools.
    if (op === 'get_math_capabilities') return { available: false, reason: formulaEnabled() ? 'Use Insert Formula and Edit Formula in the Edit workspace.' : 'Enable Formula Editing in Data File Viewer settings to use formula tools.' };
    if (op === 'get_block') { method = 'read_block'; args.page_no = args.page; delete args.page; args.block_id = args.block; delete args.block; }
    if ((isFormula(op) || (op === 'apply_edit' && isFormula(args.command?.kind))) && !formulaEnabled())
      throw failure(hostError('REFUSED', 'Enable Formula Editing in Data File Viewer settings to use formula tools.', { reason: 'formula_editing_disabled', status: 422 }));
    if (EDITS.has(op)) {
      // The viewer's `kind` is the mark type (Highlight/Underline/StrikeOut) and belongs in the engine's `mark`;
      // the command's own `kind` is the edit kind. Both revision spellings are frame fields, not command fields.
      const { revision, expected_revision, kind, ...command } = args;
      if (op === 'annot.mark' && kind !== undefined) command.mark = kind;
      method = 'apply_edit'; args = { command: { ...command, kind: op } };
    }
    else if (!READS.has(op)) throw failure(hostError('UNAVAILABLE', `The native host does not implement ${op}.`, { reason: 'not_implemented' }));
    if (['render_page', 'get_page_text', 'get_page_lines', 'search_page', 'get_page_links'].includes(method) && 'page' in args) { args.page_no = args.page; delete args.page; }
    if ('v' in args) { args.version = args.v; delete args.v; }
    if (method === 'export_verified') { delete args.defer_saved; if ('path' in args) { args.destination = args.path; delete args.path; } }
    if (method === 'list_recoveries') args.sweep = false;
    const expectedRevision = params.revision ?? (EDITS.has(op) ? params.expected_revision : undefined) ?? state.revision;
    if (method !== 'start_search') delete args.revision;
    else if ('revision' in args) { args.expected_revision = args.revision; delete args.revision; }
    const mutation = MUTATIONS.has(method);
    const sessionId = method === 'get_capabilities' || method === 'list_recoveries' ? undefined : state.session_id;
    const w = worker;
    if (mutation) ownMutations++;
    try {
      const result = await w.request(method, { sessionId, params: args, ...(MUTATIONS.has(method) ? { expectedRevision } : {}) });
      let value = result;
      if (method === 'get_capabilities') {
        const keep = (kind: string) => !unreleased(kind) && (formulaEnabled() || !isFormula(kind));
        value = { ...result, edit_kinds: (result.edit_kinds ?? []).filter((kind: string) => releasedKind(kind) && keep(kind)) };
        for (const list of ['methods', 'operations']) if (Array.isArray(result[list])) value[list] = result[list].filter((op: string) => keep(op) && !UNIMPLEMENTED.has(op));
        // The worker reports the search options under engine.search; the viewer bundle reads capabilities.search (SEARCH_PROTOCOL.md).
        if (value.search === undefined && result.engine?.search) value.search = result.engine.search;
      }
      if (result?.resource) {
        const r = result.resource;
        if (!Number.isSafeInteger(r.length) || r.length < 0 || r.length > MAX_RESOURCE_BYTES) {
          await w.request('release_resource', { sessionId, params: { handle: r.handle } });
          throw failure(hostError('RESOURCE_LIMIT', 'The native resource exceeds the host byte limit.', { reason: 'host_resource_limit' }));
        }
        let bytes: Buffer;
        try { bytes = await w.readResource(sessionId!, r); }
        finally { await w.request('release_resource', { sessionId, params: { handle: r.handle } }).catch(() => { }); }
        value = r.mime === 'application/json' ? JSON.parse(bytes.toString('utf8')) : { mime: r.mime, base64: bytes.toString('base64'), length: bytes.length };
      }
      if (method === 'get_state' && state.session_id === sessionId) state = value;
      // own mutations suppress worker events, so re-read the revision or the next edit/Save sends a stale one
      if (mutation && sessionId && state.session_id === sessionId) state = await w.request('get_state', { sessionId, params: {} });
      if (method === 'list_recoveries') {
        const info = await request('get_document_info') as any;
        value = { ...value, recoveries: value.recoveries.filter((r: any) => r.source_path === info.path) };
      }
      return value;
    } catch (e) { throw failure(e as Err); }
    finally { if (mutation) ownMutations--; }
  }

  // Save As: the worker writes a verified (smaller, when possible) copy into extension storage, the host re-verifies it
  // against the receipt, copies it to the target, reads the target back and acknowledges the receipt (mark_saved). The original is never written.
  async function exportTo(target: vscode.Uri): Promise<void> {
    if (target.scheme === 'file' && path.resolve(target.fsPath) === path.resolve(source)) throw hostError('REFUSED', 'Export to a different file; the original PDF is never overwritten.', { status: 422 });
    const staging = path.join(dirs.work, `export-${crypto.randomUUID()}.pdf`);
    try {
      let result: any;
      try { result = await request('export_verified', { path: staging, revision: state.revision, compact: true }); }
      catch (e: any) {
        // Signed, or the rewrite is not smaller: the engine wrote nothing, so stage the ordinary copy instead.
        if (!NO_SMALLER_COPY.has(e?.reason)) throw e;
        result = await request('export_verified', { path: staging, revision: state.revision });
      }
      const bytes = fs.readFileSync(staging);
      const receipt = result?.receipt;
      // A smaller copy is checked against its own size and digest; the receipt's state fields name the edit it rewrites.
      const [length, digest] = receipt?.compact ? [receipt.file_length, receipt.file_digest] : [receipt?.length, receipt?.digest];
      if (!receipt || bytes.length !== length || sha256(bytes) !== digest || bytes.subarray(0, 5).toString('latin1') !== '%PDF-')
        throw hostError('INTEGRITY_FAILED', 'The exported copy did not match the worker receipt; nothing was written to the target.', { status: 422 });
      let back: Buffer;
      if (target.scheme === 'file') {
        const temp = path.join(path.dirname(target.fsPath), `.${path.basename(target.fsPath)}.${crypto.randomUUID()}.tmp`);
        try { fs.writeFileSync(temp, bytes, { flag: 'wx' }); fs.renameSync(temp, target.fsPath); } finally { fs.rmSync(temp, { force: true }); }
        back = fs.readFileSync(target.fsPath);
      } else {
        const vs = require('vscode') as typeof vscode;
        await vs.workspace.fs.writeFile(target, bytes);
        back = Buffer.from(await vs.workspace.fs.readFile(target));
      }
      if (!back.equals(bytes)) throw hostError('INTEGRITY_FAILED', 'The saved copy differs from the verified export. Try another location.', { status: 422 });
      await request('mark_saved', { receipt }); // the worker only accepts the receipt of the export it just made
    } finally { fs.rmSync(staging, { force: true }); }
  }

  return {
    request: (m, p) => request(m, p).catch(e => { throw asRefusal(e); }),
    exportTo: t => exportTo(t).catch(e => { throw asRefusal(e); }),
    dispose() { if (disposed) return; disposed = true; void worker.stop(); },
  };
}
