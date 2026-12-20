/* Removable pagination marks over native verified-copy history. */
(() => {
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool) return;
  Object.assign(CHANGE_LABEL, { 'page.header_footer': 'Header and footer', 'page.remove_header_footer': 'Remove headers and footers', 'page.watermark': 'Watermark', 'page.remove_watermark': 'Remove watermarks' });
  const button = document.createElement('button'); button.id = 'page-mark-tools'; button.type = 'button'; button.className = 'tbtn wide'; button.textContent = 'Header, footer, watermark'; button.disabled = true;
  document.getElementById('workspace-parking').append(button); PDFUI.addTool(button.id, 'document');
  const dialog = document.createElement('dialog'); dialog.className = 'dfv-tool-dialog'; dialog.setAttribute('aria-labelledby', 'page-mark-title');
  dialog.innerHTML = `<h2 id="page-mark-title">Headers, footers and watermarks</h2>
    <label>Action <select id="pm-action"><option value="header_footer">Add or replace header/footer</option><option value="watermark">Add or replace watermark</option><option value="remove_header_footer">Remove generated headers/footers</option><option value="remove_watermark">Remove generated watermarks</option></select></label>
    <div class="dfv-tool-fields"><label>First page <input id="pm-first" type="number" min="1" step="1" value="1"></label><label>Last page <input id="pm-last" type="number" min="1" step="1"></label></div>
    <div id="pm-header">${['Header left', 'Header centre', 'Header right', 'Footer left', 'Footer centre', 'Footer right'].map((label, i) => `<label>${label} <textarea id="pm-text${i}" rows="2" maxlength="4096"></textarea></label>`).join('')}
      <button id="pm-numbers" type="button">Put “Page 1 of n” in footer centre</button><label>Start number <input id="pm-start" type="number" min="1" max="4294967295" step="1" value="1"></label>
      <p>Tokens: &lt;&lt;1&gt;&gt; page number, &lt;&lt;n&gt;&gt; document page count, &lt;&lt;Page 1 of n&gt;&gt;. Numbers advance through the selected range.</p></div>
    <div id="pm-watermark"><label>Watermark <select id="pm-preset"><option>DRAFT</option><option>Preprint</option><option>Custom</option></select></label>
      <label>Text <textarea id="pm-watermark-text" rows="2" maxlength="4096">DRAFT</textarea></label>
      <div class="dfv-tool-fields"><label>Opacity <input id="pm-opacity" type="number" min="0" max="1" step="0.05" value="0.25"></label><label>Rotation (degrees) <input id="pm-rotation" type="number" min="-360" max="360" value="45"></label></div></div>
    <div id="pm-appearance" class="dfv-tool-fields"><label>Font size (pt, watermark 0 = fit) <input id="pm-size" type="number" min="0" max="200" value="10"></label><label>Colour <input id="pm-color" type="color" value="#808080"></label></div>
    <p>Replaces only generated marks of the selected kind on these pages. Removal does not remove ordinary page text or artwork. The standard font supports Western European text; unsupported characters refuse safely.</p>
    <p id="pm-status" role="status"></p><div class="drawing-actions"><button id="pm-apply" type="button">Apply</button><button id="pm-close" type="button">Close</button></div>`;
  document.body.append(dialog);
  const f = id => dialog.querySelector('#pm-' + id), action = f('action'), status = f('status');
  let state = null, kinds = new Set();
  function sync() {
    if (!state) return;
    const a = action.value, remove = a.startsWith('remove_'); f('header').hidden = a !== 'header_footer'; f('watermark').hidden = a !== 'watermark'; f('appearance').hidden = remove;
    for (const el of dialog.querySelectorAll('input,select,textarea,button')) el.disabled = state.busy || state.attempted;
    f('close').disabled = state.busy;
    const first = Number(f('first').value), last = Number(f('last').value);
    f('apply').disabled = state.busy || state.attempted || !kinds.has('page.' + a) || !Number.isInteger(first) || !Number.isInteger(last) || first < 1 || last < first || last > S.doc.pages.length;
  }
  function close() { if (state?.busy || state?.dirty && !confirm('Discard the unapplied page marks?')) return; dialog.close(); state = null; }
  button.onclick = () => { if (state || !S.doc || undoBlocked()) return; state = { base: { doc: S.doc.doc, layout: S.doc.layout, expected_revision: S.revision }, busy: false, attempted: false, dirty: false }; f('first').value = '1'; f('last').value = String(S.doc.pages.length); f('first').max = f('last').max = String(S.doc.pages.length); status.textContent = ''; dialog.showModal(); sync(); };
  f('numbers').onclick = () => { f('text4').value = '<<Page 1 of n>>'; state.dirty = true; };
  f('preset').onchange = () => { if (f('preset').value !== 'Custom') f('watermark-text').value = f('preset').value; state.dirty = true; };
  f('apply').onclick = async () => {
    if (f('apply').disabled || undoBlocked()) return;
    const a = action.value, first = Number(f('first').value) - 1, last = Number(f('last').value), body = { ...state.base, pages: Array.from({ length: last - first }, (_, i) => first + i) };
    if (a === 'header_footer' || a === 'watermark') {
      const color = f('color').value; body.font_size = Number(f('size').value); body.color = [1, 3, 5].map(i => parseInt(color.slice(i, i + 2), 16) / 255);
      if (a === 'header_footer') { body.text = [0, 1, 2, 3, 4, 5].map(i => f('text' + i).value); body.start_number = Number(f('start').value); }
      else { body.text = f('watermark-text').value; body.opacity = Number(f('opacity').value); body.rotation = Number(f('rotation').value); }
    }
    if (!confirm(`${a.startsWith('remove_') ? 'Remove generated' : 'Add or replace'} ${a.includes('watermark') ? 'watermarks' : 'headers and footers'} on pages ${first + 1}–${last}? Undo remains available.`)) return;
    state.busy = true; sync(); status.textContent = 'Saving page marks…'; let committed = false;
    try { const result = await request('page.' + a, body); committed = true; await afterEdit(result); refreshUndo(); state.dirty = false; dialog.close(); state = null; }
    catch (error) { state.attempted = committed || !error.refused || error.status === 409; status.textContent = state.attempted ? 'Check the document and Undo before another edit. Close and reopen this dialog; the draft is retained until you close it.' : error.body?.detail ?? error.message ?? 'The page marks were refused; your text is retained.'; if (state.attempted) { try { await resync(); } catch {} } }
    finally { if (state) { state.busy = false; sync(); } }
  };
  f('close').onclick = close; dialog.addEventListener('input', () => { if (state) state.dirty = true; sync(); }); dialog.addEventListener('change', sync);
  dialog.addEventListener('keydown', ev => ev.stopPropagation()); dialog.addEventListener('cancel', ev => { ev.preventDefault(); close(); });
  window.addEventListener('beforeunload', ev => { if (state && (state.dirty || state.busy || state.attempted)) { ev.preventDefault(); ev.returnValue = ''; } });
  request('get_capabilities', {}).then(c => { kinds = new Set(c.edit_kinds ?? []); button.disabled = !kinds.has('page.header_footer'); }, () => {});
})();
