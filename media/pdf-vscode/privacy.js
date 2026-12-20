/* Privacy operations require explicit choices and native full-rewrite verification. */
(() => {
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool) return;
  Object.assign(CHANGE_LABEL, { 'privacy.metadata': 'Replace document metadata', 'privacy.remove_hidden': 'Remove hidden information', 'privacy.redact': 'Apply redaction' });
  const categories = [['metadata', 'Info and XMP metadata'], ['attachments', 'File attachments'], ['comments', 'Comments and markups'], ['form-fields', 'Form fields (flatten appearances)'], ['hidden-text', 'Invisible and off-page text'], ['hidden-layers', 'Hidden layers'], ['bookmarks', 'Bookmarks'], ['links-actions-scripts', 'Links, actions and JavaScript'], ['private-data', 'Application private data']];
  const button = document.createElement('button'); button.id = 'privacy-tools'; button.type = 'button'; button.className = 'tbtn wide'; button.textContent = 'Redact / anonymise'; button.disabled = true;
  document.getElementById('workspace-parking').append(button); PDFUI.addTool(button.id, 'document');
  const dialog = document.createElement('dialog'); dialog.className = 'dfv-tool-dialog'; dialog.setAttribute('aria-labelledby', 'privacy-title');
  dialog.innerHTML = `<h2 id="privacy-title">Anonymise and redact a copy</h2>
    <label>Action <select id="pv-action"><option value="metadata">Replace or clear metadata</option><option value="remove_hidden">Remove chosen hidden information</option><option value="redact">Apply redaction rectangle</option></select></label>
    <div id="pv-metadata"><p>Replaces Info and clears XMP metadata. Leave all fields empty to clear both.</p>${['Title', 'Author', 'Subject', 'Keywords', 'Creator', 'Producer'].map(key => `<label>${key} <input id="pv-${key}" type="text" maxlength="8192"></label>`).join('')}</div>
    <div id="pv-hidden">${categories.map(([key, label]) => `<label><input type="checkbox" data-category="${key}"> ${label}</label>`).join('')}</div>
    <div id="pv-redact"><label>Page <input id="pv-page" type="number" min="1" step="1"></label>
      <div class="dfv-tool-fields">${['Left X', 'Top Y', 'Right X', 'Bottom Y'].map((label, i) => `<label>${label} (pt) <input id="pv-r${i}" type="number" min="0" step="0.1"></label>`).join('')}</div>
      <p>Removes text, images and vector content within this displayed rectangle, then draws a black box. Unsupported content refuses the entire operation. Existing redaction marks must be handled separately.</p></div>
    <p>The working copy is fully rewritten. Export a new copy after applying. Your original file is preserved; Undo can restore the previous working revision.</p>
    <p id="pv-status" role="status"></p><div class="drawing-actions"><button id="pv-apply" type="button">Apply to working copy</button><button id="pv-close" type="button">Close</button></div>`;
  document.body.append(dialog); const f = id => dialog.querySelector('#pv-' + id); let state = null, kinds = new Set();
  function sync() { if (!state) return; for (const id of ['metadata', 'hidden', 'redact']) f(id).hidden = f('action').value !== (id === 'hidden' ? 'remove_hidden' : id);
    for (const el of dialog.querySelectorAll('input,select,button')) el.disabled = state.busy || state.attempted;
    f('close').disabled = state.busy; f('apply').disabled = state.busy || state.attempted || !kinds.has('privacy.' + f('action').value) || f('action').value === 'remove_hidden' && !dialog.querySelector('[data-category]:checked'); }
  function close() { if (state?.busy || state?.dirty && !confirm('Discard the unapplied privacy choices?')) return; dialog.close(); state = null; }
  button.onclick = () => { if (state || !S.doc || undoBlocked()) return; state = { base: { doc: S.doc.doc, layout: S.doc.layout, expected_revision: S.revision }, dirty: false, busy: false, attempted: false };
    f('page').value = String((S.currentPage ?? 0) + 1); f('page').max = String(S.doc.pages.length); f('status').textContent = ''; dialog.showModal(); sync(); };
  f('apply').onclick = async () => {
    if (f('apply').disabled || undoBlocked()) return; const action = f('action').value, body = { ...state.base };
    if (action === 'metadata') body.fields = Object.fromEntries(['Title', 'Author', 'Subject', 'Keywords', 'Creator', 'Producer'].map(key => [key, f(key).value]));
    if (action === 'remove_hidden') body.categories = [...dialog.querySelectorAll('[data-category]:checked')].map(el => el.dataset.category);
    if (action === 'redact') {
      const page = Number(f('page').value) - 1, rect = [0, 1, 2, 3].map(i => Number(f('r' + i).value));
      if (!Number.isInteger(page) || page < 0 || page >= S.doc.pages.length || [0, 1, 2, 3].some(i => f('r' + i).value === '') || rect.some(v => !Number.isFinite(v)) || rect[2] <= rect[0] || rect[3] <= rect[1]) { f('status').textContent = 'Enter a valid page and rectangle with positive width and height.'; return; }
      body.regions = [{ page, rect }];
    }
    const label = action === 'metadata' ? 'Replace document metadata and clear XMP metadata' : action === 'redact' ? `Permanently redact this rectangle on page ${body.regions[0].page + 1} in the exported copy` : `Remove: ${body.categories.map(id => categories.find(c => c[0] === id)[1]).join(', ')}`;
    if (!confirm(`${label}? This rewrites the working PDF. The original is preserved. Export a new copy after applying.`)) return;
    state.busy = true; sync(); f('status').textContent = 'Rewriting the working copy…'; let committed = false;
    try {
      const result = await request('privacy.' + action, body); committed = true; await afterEdit(result); refreshUndo(); state.dirty = false; state.attempted = true;
      const report = result.privacy_report; f('status').textContent = `${result.reason}\n${report?.removed ? report.removed.map(r => `${r.label}: ${r.count}`).join('\n') : report ? `${report.regions} regions; ${report.glyphs} glyphs, ${report.images_removed} images removed; ${report.paths_removed} vector paths removed.` : ''}`;
    } catch (error) { state.attempted = committed || !error.refused || error.status === 409; f('status').textContent = state.attempted ? 'Check the current document and Undo; close and reopen this dialog before another edit.' : error.body?.detail ?? error.message ?? 'Privacy editing was refused. Nothing was saved.'; if (state.attempted) { try { await resync(); } catch {} } }
    finally { if (state) { state.busy = false; sync(); } }
  };
  f('close').onclick = close; dialog.addEventListener('input', () => { if (state) state.dirty = true; sync(); }); dialog.addEventListener('change', sync);
  dialog.addEventListener('keydown', ev => ev.stopPropagation()); dialog.addEventListener('cancel', ev => { ev.preventDefault(); close(); });
  window.addEventListener('beforeunload', ev => { if (state && (state.dirty || state.busy || state.attempted)) { ev.preventDefault(); ev.returnValue = ''; } });
  request('get_capabilities', {}).then(c => { kinds = new Set(c.edit_kinds ?? []); button.disabled = !kinds.has('privacy.metadata'); }, () => {});
})();
