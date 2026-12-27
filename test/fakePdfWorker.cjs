// Scripted PDF transport faults only; real feature/fidelity checks use the pinned Rust worker.
const fs = require('node:fs');
const reply = (id, result) => process.stdout.write(JSON.stringify({ protocol_version: 1, request_id: id, result }) + '\n');
const state = { session_id: 'test-session', revision: 0, dirty: false, layout: 'test-layout', page_count: 1, pid: process.pid };
let buffer = '';
let resourceFault, heldMutation, turnedAway = 0;
// Every edit kind the integrated engine advertises: 0.1.x kinds plus the stage-gated ones (R-GATE).
const CAPABILITIES = ['annot.note', 'annot.mark', 'annot.update', 'annot.delete', 'page.rotate', 'page.delete', 'page.reorder', 'text.replace', 'text.style', 'text.reflow', 'list.remove_marker',
  'formula.insert', 'formula.replace', 'formula.replace_pdftex', 'annot.draw', 'annot.move', 'annot.resize', 'annot.style', 'annot.reply', 'annot.review',
  'bookmark.add', 'bookmark.rename', 'bookmark.target', 'bookmark.move', 'bookmark.delete', 'bookmark.open', 'bookmark.promote', 'link.add', 'link.set', 'link.delete',
  'page.header_footer', 'page.remove_header_footer', 'page.watermark', 'page.remove_watermark', 'privacy.metadata', 'privacy.remove_hidden', 'privacy.redact'];
process.stdin.on('data', chunk => {
  buffer += chunk;
  for (let nl; (nl = buffer.indexOf('\n')) >= 0;) {
    const m = JSON.parse(buffer.slice(0, nl)); buffer = buffer.slice(nl + 1);
    fs.appendFileSync(process.env.DFV_FAKE_PDF_LOG, JSON.stringify({ method: m.method, params: m.params }) + '\n');
    const fault = m.params?.fault ?? m.params?.command?.fault;
    if (fault === 'hold-mutation') { heldMutation = m.request_id; continue; }
    if (m.method === 'cancel_search' && m.params?.resume && heldMutation !== undefined) { reply(heldMutation, { ...state }); heldMutation = undefined; }
    if (fault === 'hang') continue;
    if (fault === 'reads-full' && turnedAway++ < 3) { process.stdout.write(JSON.stringify({ protocol_version: 1, request_id: m.request_id, error: { code: 'UNAVAILABLE', reason: 'session_reads_full', message: 'Too many reads are pending for this session.' } }) + '\n'); continue; }
    if (fault === 'oversized-partial') { process.stdout.write(Buffer.alloc(8 * 1024 * 1024 + 1, 120)); continue; }
    if (fault === 'oversized-line') { reply(m.request_id, 'x'.repeat(8 * 1024 * 1024)); continue; }
    if (fault === 'malformed-frame') { process.stdout.write('invalid JSON\n'); continue; }
    if (fault === 'resource' || fault === 'resource-base64') { resourceFault = fault; reply(m.request_id, { resource: { handle: 'bad-resource', mime: 'image/png', length: 1 } }); continue; }
    if (m.method === 'read_resource') { reply(m.request_id, { handle: 'bad-resource', mime: 'image/png', offset: 0, length: resourceFault === 'resource-base64' ? 1 : 0, total: 1, eof: resourceFault === 'resource-base64', data: resourceFault === 'resource-base64' ? '/x==' : '' }); continue; }
    if (m.method === 'get_capabilities') { reply(m.request_id, { edit_kinds: CAPABILITIES, methods: ['get_state', 'list_formulas', 'list_recoveries'] }); continue; }
    reply(m.request_id, m.method === 'open_document' ? { ...state } : m.method.startsWith('cancel_') ? { cancelled: true } : { ...state });
  }
});
process.stdin.on('end', () => process.exit(0));
